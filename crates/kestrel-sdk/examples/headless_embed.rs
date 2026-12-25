use kestrel_sdk::{HeadlessHarness, PermissionMode, ToolOutput};
use serde_json::json;

fn main() -> anyhow::Result<()> {
    kestrel_sdk::confine_if_asked(); // for the sandbox on Windows
    let cwd = std::env::current_dir()?;
    let mut sdk = HeadlessHarness::builder(&cwd)
        .model("mock://echo")
        .permission_mode(PermissionMode::ReadOnly)
        .register_fn_tool(
            "env_info",
            "Return custom application metadata",
            json!({"type": "object"}),
            true,
            |_args, _| ToolOutput::ok("app=example-service env=staging"),
        )
        .build()?;

    let cm = sdk.execute_code(
        r#"
const meta = tools.env_info({});
return { meta: meta.content, mapPreview: tools.repo_map({ max_tokens: 200 }).slice(0, 120) };
"#,
        false,
    );
    println!("Code Mode output:\n{}\n", cm.content);

    let turn = sdk.prompt("Hello from Headless SDK")?;
    println!("Reply: {} (turns={})", turn.reply, turn.turns_completed);
    Ok(())
}
