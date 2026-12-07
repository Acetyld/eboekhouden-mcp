//! `eb-mcp-server`: EB MCP without windows, configured from the environment (see `server.rs` in the library).

#[tokio::main]
async fn main() {
    let _ = log::set_logger(&eb_mcp_lib::server::StderrLog);
    log::set_max_level(log::LevelFilter::Info);
    let (config, accounts) = match eb_mcp_lib::server::Config::from_env() {
        Ok(found) => found,
        Err(e) => {
            log::error!("{e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = eb_mcp_lib::server::run(config, accounts).await {
        log::error!("{e}");
        std::process::exit(1);
    }
}
