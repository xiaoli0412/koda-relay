//! A GUI entry point without a console. The CLI keeps stdin and stdout for MCP.
#![windows_subsystem = "windows"]

fn main() {
    if let Err(error) = koda_relay::panel::launch() {
        rfd::MessageDialog::new()
            .set_title("Koda Relay")
            .set_level(rfd::MessageLevel::Error)
            .set_description(format!("无法打开面板。{error}\n原配置已保留。"))
            .show();
    }
}
