//! `tx-home-themes`: the `home-themes` plugin as its own program.

fn main() -> std::process::ExitCode {
    tx_core::sdk::main(vec![Box::new(tx_home_themes::HomeThemesPlugin)])
}
