use crate::tools::{ToolContext, ToolOutput};
use anyhow::{bail, Result};
pub use kestrel_core::vm::{
    CodeModeVm as CoreCodeModeVm, VmExecutionReport, VmHost, VmLimits, VmToolOutput,
    VmToolSearchHit,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

struct NativeVmHost<'a> {
    ctx: &'a ToolContext,
    start: Instant,
}

impl<'a> VmHost for NativeVmHost<'a> {
    fn call_tool(&mut self, name: &str, args: Value) -> Result<VmToolOutput> {
        let Some(ref catalog) = self.ctx.catalog else {
            bail!("host tool catalog unavailable");
        };
        let Some(tool) = catalog.get(name) else {
            bail!("unknown tool '{name}' (use search_tools() to discover tools)");
        };
        let out = tool.execute(args, self.ctx);
        Ok(VmToolOutput {
            is_error: out.is_error,
            content: out.content,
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

        let outputs: Vec<ToolOutput> = if all_read_only && specs.len() > 1 {
            std::thread::scope(|s| {
                let handles: Vec<_> = specs
                    .into_iter()
                    .map(|(name, args)| {
                        let ctx = self.ctx;
                        s.spawn(move || match catalog.get(&name) {
                            Some(t) => t.execute(args, ctx),
                            None => ToolOutput::err(format!("unknown tool '{name}'")),
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            })
        } else {
            specs
                .into_iter()
                .map(|(name, args)| match catalog.get(&name) {
                    Some(t) => t.execute(args, self.ctx),
                    None => ToolOutput::err(format!("unknown tool '{name}'")),
                })
                .collect()
        };

        outputs
            .into_iter()
            .map(|o| VmToolOutput {
                is_error: o.is_error,
                content: o.content,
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
        let mut host = NativeVmHost {
            ctx,
            start: Instant::now(),
        };
        CoreCodeModeVm::execute(src, &mut host, limits)
    }
}
