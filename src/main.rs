#![cfg_attr(windows, windows_subsystem = "windows")]

use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "pipclaw", version)]
struct Cli {
    /// Run as a Claude Code permission hook.
    #[arg(long)]
    hook: bool,
    /// Run an action with the remaining arguments.
    #[arg(long, num_args = 1.., allow_hyphen_values = true, value_name = "ARGS")]
    action: Option<Vec<String>>,
}

fn main() {
    // Hook mode is routed before clap and before touching the console: it must
    // always print exactly one decision JSON and exit 0, whatever the args.
    if std::env::args_os().nth(1).is_some_and(|a| a == "--hook") {
        pipclaw::hook::hook_main();
        return;
    }
    // MCP server mode: stdout carries JSON-RPC only, so it also skips clap.
    if std::env::args_os().nth(1).is_some_and(|a| a == "--mcp") {
        pipclaw::mcp::mcp_main();
        return;
    }
    pipclaw::platform::attach_parent_console();
    let cli = Cli::parse();
    if let Some(args) = cli.action {
        std::process::exit(pipclaw::action::run_action(args));
    } else if let Err(e) = pipclaw::app::run_gui() {
        // Started by double-click there is no console: say it in a dialog.
        eprintln!("{e:#}");
        rfd::MessageDialog::new()
            .set_title("pipclaw could not start")
            .set_description(format!("{e:#}"))
            .set_level(rfd::MessageLevel::Error)
            .show();
        std::process::exit(1);
    }
}
