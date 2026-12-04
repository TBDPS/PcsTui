use anyhow::Result;
use clap::Parser;
use pcstui::cli::{Cli, run};

#[tokio::main]
async fn main() {
    if let Err(err) = real_main().await {
        eprintln!("错误: {err:#}");
        std::process::exit(1);
    }
}

async fn real_main() -> Result<()> {
    let cli = Cli::parse();
    run(cli).await
}
