//! Rivet's local developer diagnostics console.

mod capture;
mod conditions;
mod demo;
mod gateway;
mod labels;
mod launch;
mod mcp;
mod processes;
mod proxy;
mod report;
mod ui;

/// Returns startup failures to the developer's terminal.
fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        return tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(mcp::serve());
    }
    launch::run()
}
