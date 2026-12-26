//! cargo run --example verify_panel -- <新的本机输出目录>
#[cfg(all(debug_assertions, feature = "panel"))]
fn main() -> anyhow::Result<()> {
    let out = std::env::args_os()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("缺少新建输出目录参数"))?;
    koda_relay::panel::acceptance::run(std::path::PathBuf::from(out))
}

#[cfg(not(all(debug_assertions, feature = "panel")))]
fn main() {
    eprintln!("需要包含 panel 的 debug 构建。");
}
