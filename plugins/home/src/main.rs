//! `tx-home`: the `home` plugin as its own program. Its backdrop is another plugin's program,
//! started by the TUI (see [`tx_home::run`]).

fn main() -> std::process::ExitCode {
    tx_core::sdk::main(vec![Box::new(tx_home::HomePlugin)])
}
