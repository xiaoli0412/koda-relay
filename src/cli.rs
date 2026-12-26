//! Command line surface. It never submits media without the MCP or UI confirmation path.
use crate::{
    config::{Config, Kind, Provider, Store},
    magpie, mcp, task,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{env, path::PathBuf, process::Command};

pub fn status(s: &Store, c: &Config) -> Value {
    let mut lanes = json!({});
    for k in Kind::ALL {
        let p = c.active(k);
        let model = if matches!(
            p,
            Provider::Official | Provider::Assistant | Provider::Disabled
        ) {
            ""
        } else {
            &c.lane(k).model
        };
        let note = c
            .check(k)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_else(|| "已配置，未请求生成".into());
        lanes[serde_json::to_value(k).unwrap().as_str().unwrap()] =
            json!({"provider":p,"model":model,"note":note});
    }
    json!({"version":env!("CARGO_PKG_VERSION"),"mode":if c.official{"koda"}else{"personal"},
        "routes":lanes,"output":c.output,"settings_saved":s.root.join("channels.dpapi").is_file(),
        "magpie_installed":magpie::app_path().is_ok(),"automatic_fallback":false,"submitted":false})
}
pub fn open_panel() -> Result<()> {
    anyhow::ensure!(
        cfg!(feature = "panel"),
        "当前构建不含桌面功能，请使用含 panel 的发布包。"
    );
    let panel = env::current_exe()?;
    if !panel.is_file() {
        bail!("未找到当前 Koda Relay 程序。");
    }
    use std::os::windows::process::CommandExt;
    Command::new(panel)
        .arg("--panel")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x08000000)
        .spawn()
        .context("面板启动失败")?;
    Ok(())
}
pub fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let s = Store::current()?;
    let c = s.load()?;
    let output = match args.as_slice() {
        ["--mcp"] | ["mcp"] => return mcp::serve(&s),
        ["status"] => status(&s, &c),
        ["models"] => {
            anyhow::ensure!(!c.official, "请先切回个人渠道。");
            serde_json::to_value(magpie::Gateway::connect()?.catalog()?)?
        }
        ["doctor"] => {
            let mut report = status(&s, &c);
            if c.active(Kind::Image) == Provider::Magpie {
                let list = magpie::Gateway::connect()?.catalog()?;
                let selected = &c.lane(Kind::Image).model;
                report["image_catalog"] = json!({"count":list.images.len(),"selected_found":list.images.contains(selected),
                    "poll":list.poll,"live_generation":false});
            }
            report
        }
        ["panel"] => {
            open_panel()?;
            json!({"opened":true})
        }
        ["history"] => Value::Array(
            task::history(&s)?
                .iter()
                .take(60)
                .map(|j| j.public())
                .collect(),
        ),
        ["query", ticket] => {
            task::query(&s, &c, ticket.parse().context("任务号应为 UUID")?)?.public()
        }
        ["image-check"] => task::image_check(&s, None)?,
        ["image-check", path] => {
            let p = PathBuf::from(path);
            let local = if p.is_relative() {
                std::path::absolute(p)?
            } else {
                p
            };
            task::image_check(&s, Some(&local))?
        }
        [v] if *v == "--version" => json!({"version":env!("CARGO_PKG_VERSION")}),
        [] | ["help"] | ["--help"] => {
            println!(
                "Koda Relay {}\nstatus | doctor | models | panel | --mcp | history | query <ticket> | image-check [existing-image-path]\nimage-check 只读取本机已有图片，绝不发起生成请求。",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        _ => bail!("参数无效，请使用 --help。"),
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
