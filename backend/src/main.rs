#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    match arguments.as_slice() {
        [] => mimir::run().await,
        [command] if command == "mcp-server" => mimir::run_mcp_server().await,
        [command] if command == "--help" || command == "-h" => {
            println!(
                "Usage: mimir [mcp-server]\n\nRun the web application, or serve its built-in MCP tools over stdio."
            );
            Ok(())
        }
        _ => anyhow::bail!("Unknown arguments. Use mimir --help for usage."),
    }
}
