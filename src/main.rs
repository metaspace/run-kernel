use anyhow::Result;

mod command;
mod config;
mod output;
mod run;
mod signal;
mod terminal;

fn main() -> Result<()> {
    let args = config::get_config()?;

    if args.print_config {
        println!("{:#?}", &args);
        return Ok(());
    }

    signal::install_handlers()?;

    let config = &args.config;
    let result = run::run_kernel(&config.run_config);
    signal::exit_with_received();
    result
}
