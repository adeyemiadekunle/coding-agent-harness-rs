use crate::llm::types::ContentPart;
use crate::tools::gate::{unknown_tool, GatedOutput};
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::{bail, Result};
pub use kestrel_core::vm::{
    describe_failed_calls, CodeModeVm as CoreCodeModeVm, VmExecutionReport, VmHost, VmLimits,
    VmToolOutput, VmToolSearchHit, RECOMMENDED_STACK_BYTES,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct NativeVmHost<'a> {
    ctx: &'a ToolContext,
    start: Instant,
    /// Time spent in tools, which have limits of their own and may wait for an approval.
    in_tools: Duration,
    hook_context: Vec<String>,
    images: Vec<ContentPart>,
}

impl NativeVmHost<'_> {
    fn tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let tool = self.ctx.catalog.as_ref()?.get(name)?;
        Some(tool.for_scripts().unwrap_or_else(|| tool.clone()))
    }

    fn take(&mut self, out: GatedOutput) -> VmToolOutput {
        const MAX_IMAGES: usize = 5;
        self.hook_context.extend(out.hook_context);
        let room = MAX_IMAGES.saturating_sub(self.images.len());
        self.images
            .extend(out.output.extra_parts.into_iter().take(room));
        VmToolOutput {
            is_error: out.output.is_error,
            content: out.output.content,
        }
    }
}

impl<'a> VmHost for NativeVmHost<'a> {
    fn call_tool(&mut self, name: &str, args: Value) -> Result<VmToolOutput> {
        if self.ctx.catalog.is_none() {
            bail!("host tool catalog unavailable");
        }
        let Some(tool) = self.tool(name) else {
            bail!(
                "{} (use search_tools() to discover tools)",
                unknown_tool(name, self.ctx)
            );
        };
        let start = Instant::now();
        let out = self.ctx.gate.execute(name, Some(tool), args, self.ctx);
        self.in_tools += start.elapsed();
        Ok(self.take(out))
    }

    fn call_tools_parallel(&mut self, specs: Vec<(String, Value)>) -> Vec<VmToolOutput> {
        const AT_ONCE: usize = 8;
        if self.ctx.catalog.is_none() {
            return specs
                .into_iter()
                .map(|_| VmToolOutput {
                    is_error: true,
                    content: "host tool catalog unavailable".into(),
                })
                .collect();
        }

        let start = Instant::now();
        let (gate, ctx) = (&self.ctx.gate, self.ctx);
        let specs: Vec<_> = specs
            .into_iter()
            .map(|(name, args)| (self.tool(&name), name, args))
            .collect();
        let at_once = if gate.hooks.is_empty()
            && specs
                .iter()
                .all(|(tool, _, args)| tool.as_ref().is_some_and(|t| t.runs_alongside(args, ctx)))
        {
            AT_ONCE.min(specs.len())
        } else {
            1
        };
        let outputs: Vec<GatedOutput> = if at_once > 1 {
            let next = AtomicUsize::new(0);
            let turn = crate::turn::current();
            let slots: Vec<Mutex<Option<GatedOutput>>> =
                specs.iter().map(|_| Mutex::new(None)).collect();
            std::thread::scope(|s| {
                let work = || {
                    let _turn = crate::turn::join(turn.clone());
                    while let Some((n, (tool, name, args))) = {
                        let n = next.fetch_add(1, Ordering::Relaxed);
                        specs.get(n).map(|spec| (n, spec))
                    } {
                        let out = gate.execute(name, tool.clone(), args.clone(), ctx);
                        *slots[n].lock().unwrap() = Some(out);
                    }
                };
                let workers: Vec<_> = (0..at_once).map(|_| s.spawn(work)).collect();
                for worker in workers {
                    // A tool that panicked left its slot empty.
                    let _ = worker.join();
                }
            });
            slots
                .into_iter()
                .map(|slot| {
                    slot.into_inner().unwrap().unwrap_or_else(|| GatedOutput {
                        output: ToolOutput::err("internal error: tool panicked"),
                        hook_context: Vec::new(),
                    })
                })
                .collect()
        } else {
            specs
                .into_iter()
                .map(|(tool, name, args)| gate.execute(&name, tool, args, ctx))
                .collect()
        };

        self.in_tools += start.elapsed();
        outputs.into_iter().map(|out| self.take(out)).collect()
    }

    fn search_tools(&self, query: &str, limit: usize) -> Vec<VmToolSearchHit> {
        let Some(ref catalog) = self.ctx.catalog else {
            return Vec::new();
        };
        catalog
            .search(query, limit)
            .into_iter()
            .map(|h| VmToolSearchHit {
                name: h.name,
                score: h.score,
                signature: h.signature,
                description: h.description,
                parameters: h.parameters,
            })
            .collect()
    }

    fn load_state(&self) -> BTreeMap<String, Value> {
        self.ctx.vm_state.lock().unwrap().clone()
    }

    fn save_state(&mut self, state: BTreeMap<String, Value>) {
        *self.ctx.vm_state.lock().unwrap() = state;
    }

    fn elapsed_us(&self) -> u128 {
        self.start.elapsed().as_micros()
    }

    fn is_timed_out(&self, timeout: Duration) -> bool {
        crate::turn::stopped() || self.start.elapsed().saturating_sub(self.in_tools) > timeout
    }
}

/// Native host wrapper around `kestrel_core::vm::CodeModeVm`.
pub struct CodeModeVm;

impl CodeModeVm {
    pub fn execute(src: &str, ctx: &ToolContext, limits: VmLimits) -> Result<VmExecutionReport> {
        Self::execute_with_images(src, ctx, limits).map(|(report, _)| report)
    }

    /// Also returns the images that tools gave the script, which cannot hold them itself.
    pub fn execute_with_images(
        src: &str,
        ctx: &ToolContext,
        limits: VmLimits,
    ) -> Result<(VmExecutionReport, Vec<ContentPart>)> {
        // The interpreter recurses with the script, and callers may be on small worker stacks.
        let turn = crate::turn::current();
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("codemode-vm".into())
                .stack_size(RECOMMENDED_STACK_BYTES)
                .spawn_scoped(scope, || {
                    let _turn = crate::turn::join(turn);
                    Self::execute_on_this_stack(src, ctx, limits)
                })
                .map_err(|e| anyhow::anyhow!("cannot start Code Mode thread: {e}"))?
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error: Code Mode VM panicked")))
        })
    }

    fn execute_on_this_stack(
        src: &str,
        ctx: &ToolContext,
        limits: VmLimits,
    ) -> Result<(VmExecutionReport, Vec<ContentPart>)> {
        let mut host = NativeVmHost {
            ctx,
            start: Instant::now(),
            in_tools: Duration::ZERO,
            hook_context: Vec::new(),
            images: Vec::new(),
        };
        let result = CoreCodeModeVm::execute(src, &mut host, limits);
        // Hook context is for the model, not the script, so surface it next to `console.log`.
        match result {
            Ok(mut report) => {
                report.logs.extend(host.hook_context);
                Ok((report, host.images))
            }
            Err(e) if host.hook_context.is_empty() => Err(e),
            Err(e) => Err(anyhow::anyhow!("{e}\n{}", host.hook_context.join("\n"))),
        }
    }
}
