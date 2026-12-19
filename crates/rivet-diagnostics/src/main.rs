//! Rivet's local developer diagnostics console.

mod capture;
mod demo;
mod gateway;
mod labels;
mod launch;
mod processes;
mod proxy;
mod ui;

/// Returns startup failures to the developer's terminal.
fn main() -> anyhow::Result<()> {
    launch::run()
}
