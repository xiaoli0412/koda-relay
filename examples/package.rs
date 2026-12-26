//! 只复制发布白名单里的文件，拒绝合并到已有目录或夹带本机数据。
//! cargo run --locked --example package -- <release文件夹> <新的绝对路径>
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write,
    fs,
    path::{Path, PathBuf},
};
const DOCS: &[&str] = &[
    "README.md",
    "docs/接入Koda.md",
    "docs/配置与费用控制.md",
    "docs/架构与维护.md",
    "docs/故障排查.md",
    "docs/图片验证记录.md",
    "docs/UI-DESIGN.md",
    "skills/koda-relay/SKILL.md",
    "docs/ui/home.png",
    "docs/ui/channels.png",
    "docs/ui/history.png",
    "docs/ui/help.png",
];
fn copy_checked(root: &Path, dest: &Path, rel: &str, report: &mut String) -> Result<()> {
    let from = root.join(rel);
    let to = dest.join(rel);
    ensure!(from.is_file() && !from.is_symlink(), "缺少白名单文件 {rel}");
    ensure!(!to.try_exists()?, "拒绝覆盖 {rel}");
    fs::create_dir_all(to.parent().context("无效目录")?)?;
    let expected = Sha256::digest(fs::read(&from)?);
    fs::copy(&from, &to)?;
    ensure!(
        Sha256::digest(fs::read(&to)?) == expected,
        "复制后校验失败 {rel}"
    );
    writeln!(report, "{expected:x}  {rel}")?;
    Ok(())
}
fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let input = args.next().context("请指定已编译 release 目录")?;
    let dest = args.next().context("请指定一个尚不存在的本机绝对路径")?;
    ensure!(args.next().is_none(), "仅接受两个参数");
    koda_relay::config::local_path(&dest)?;
    fs::create_dir(&dest).context("需要新目录，且父目录已经存在")?;
    let mut hashes = String::new();
    for name in ["koda-panel.exe", "koda-relay.exe"] {
        copy_checked(&input, &dest, name, &mut hashes)?;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for &name in DOCS {
        copy_checked(root, &dest, name, &mut hashes)?;
    }
    fs::write(dest.join("SHA256SUMS.txt"), &hashes)?;
    println!("已核验 {} 个文件。", hashes.lines().count());
    Ok(())
}
