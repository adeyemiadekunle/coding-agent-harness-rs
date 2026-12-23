use crate::tools::gate::GatedOutput;
use crate::tools::{ToolContext, ToolOutput};
use anyhow::{bail, Result};
pub use kestrel_core::vm::{
    CodeModeVm as CoreCodeModeVm, VmExecutionReport, VmHost, VmLimits, VmToolOutput,
    VmToolSearchHit, RECOMMENDED_STACK_BYTES,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

struct NativeVmHost<'a> {
    ctx: &'a ToolContext,
    start: Instant,
    hook_context: Vec<String>,
}

impl<'a> VmHost for NativeVmHost<'a> {
    fn call_tool(&mut self, name: &str, args: Value) -> Result<VmToolOutput> {
        let Some(ref catalog) = self.ctx.catalog else {
            bail!("host tool catalog unavailable");
        };
        let Some(tool) = catalog.get(name) else {
            bail!("unknown tool '{name}' (use search_tools() to discover tools)");
        };
        let out = self
            .ctx
            .gate
            .execute(name, Some(tool.clone()), args, self.ctx);
        self.hook_context.extend(out.hook_context);
        Ok(VmToolOutput {
            is_error: out.output.is_error,
            content: out.output.content,
        })
    }

    fn call_tools_parallel(&mut self, specs: Vec<(String, Value)>) -> Vec<VmToolOutput> {
        let Some(ref catalog) = self.ctx.catalog else {
            return specs
                .into_iter()
                .map(|_| VmToolOutput {
                    is_error: true,
                    content: "host tool catalog unavailable".into(),
                })
                .collect();
        };

        let all_read_only = specs
            .iter()
            .all(|(n, _)| catalog.get(n).is_some_and(|t| t.is_read_only()));

        let gate = &self.ctx.gate;
        let outputs: Vec<GatedOutput> = if all_read_only && gate.hooks.is_empty() && specs.len() > 1
        {
            std::thread::scope(|s| {
                let handles: Vec<_> = specs
                    .into_iter()
                    .map(|(name, args)| {
                        let ctx = self.ctx;
                        s.spawn(move || gate.execute(&name, catalog.get(&name).cloned(), args, ctx))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or_else(|_| GatedOutput {
                            output: ToolOutput::err("internal error: tool panicked"),
                            hook_context: Vec::new(),
                        })
                    })
                    .collect()
            })
        } else {
            specs
                .into_iter()
                .map(|(name, args)| {
                    gate.execute(&name, catalog.get(&name).cloned(), args, self.ctx)
                })
                .collect()
        };

        outputs
            .into_iter()
            .map(|o| {
                self.hook_context.extend(o.hook_context);
                VmToolOutput {
                    is_error: o.output.is_error,
                    content: o.output.content,
                }
            })
            .collect()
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
        self.start.elapsed() > timeout
    }
}

/// Native host wrapper around `kestrel_core::vm::CodeModeVm`.
pub struct CodeModeVm;

impl CodeModeVm {
    pub fn execute(src: &str, ctx: &ToolContext, limits: VmLimits) -> Result<VmExecutionReport> {
        // The interpreter recurses with the script, and callers may be on small worker stacks.
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("codemode-vm".into())
                .stack_size(RECOMMENDED_STACK_BYTES)
                .spawn_scoped(scope, || Self::execute_on_this_stack(src, ctx, limits))
                .map_err(|e| anyhow::anyhow!("cannot start Code Mode thread: {e}"))?
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error: Code Mode VM panicked")))
        })
    }

    fn execute_on_this_stack(
        src: &str,
        ctx: &ToolContext,
        limits: VmLimits,
    ) -> Result<VmExecutionReport> {
        let mut host = NativeVmHost {
            ctx,
            start: Instant::now(),
            hook_context: Vec::new(),
        };
        let result = CoreCodeModeVm::execute(src, &mut host, limits);
        // Hook context is for the model, not the script, so surface it next to `console.log`.
        match result {
            Ok(mut report) => {
                report.logs.extend(host.hook_context);
                Ok(report)
            }
            Err(e) if host.hook_context.is_empty() => Err(e),
            Err(e) => Err(anyhow::anyhow!("{e}\n{}", host.hook_context.join("\n"))),
        }
    }
}
