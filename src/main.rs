//! CLI & stdio MCP process. No web server, no permanent worker.
fn main() {
    let result = if std::env::args().nth(1).as_deref() == Some("--panel") {
        #[cfg(feature = "panel")]
        {
            koda_relay::panel::launch()
        }
        #[cfg(not(feature = "panel"))]
        {
            Err(anyhow::anyhow!("此构建未包含桌面面板。"))
        }
    } else {
        koda_relay::cli::run()
    };
    if let Err(err) = result {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
