//! 打印网关 MCP 中转对一组 Anthropic tools 会列出的 tools/list(golden 比对 agy 的二次转换用)。
//! 用法: mcp_dump <tools.json>  → stdout 输出 McpToolSpec 数组 JSON
fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).ok_or_else(|| anyhow::anyhow!("缺 tools.json"))?;
    let tools: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(path)?)?;
    let (specs, _names) = gw_agy::mcp_bridge::build_mcp_tools(&tools);
    println!("{}", serde_json::to_string(&specs)?);
    Ok(())
}
