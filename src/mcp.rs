//! Line-delimited MCP. The caller supplies creative input, never a provider URL,
//! command, authentication header, arbitrary destination or approval flag.
use crate::{
    cli,
    config::{Config, Kind, Store},
    task::{self, Input},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use uuid::Uuid;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW,
};

fn tool(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({"name":name,"description":desc,"inputSchema":{"type":"object","properties":props,
        "additionalProperties":false,"required":required}})
}
fn tools() -> Value {
    json!([
        tool(
            "koda_routes",
            "查询个人渠道或 Koda 官方模式，先用此工具。不会发出生成请求。",
            json!({}),
            &[]
        ),
        tool(
            "koda_models",
            "只读查询喜鹊媒体模型。不会提交、上传、改变当前模型或尝试其他服务。",
            json!({}),
            &[]
        ),
        tool(
            "koda_settings",
            "用户明确要求切换时，打开本机渠道面板。由用户保存后查询新状态。不要索要密钥。",
            json!({}),
            &[]
        ),
        tool(
            "koda_create",
            "仅走用户自有渠道。默认 preview=true 不提交。确认制作后传 preview=false 和预览返回的 ticket；必须由用户逐次确认。处理失败不得重试或转到官方。",
            json!({
                "kind":{"type":"string","enum":Kind::ALL},"text":{"type":"string","maxLength":6000},
                "image":{"type":"string","description":"授权的本机单张参考图片的绝对路径"},
                "size":{"type":"string","description":"可省略，按渠道可用像素或画幅"},
                "quality":{"type":"string","enum":["low","medium","high","auto"]},
                "seconds":{"type":"integer","minimum":4,"maximum":12},
                "preview":{"type":"boolean","default":true},"ticket":{"type":"string","description":"沿用预览返回的本机 UUID，重复提交同一编号不会再次下单"}
            }),
            &["kind", "text"]
        ),
        tool(
            "koda_check",
            "仅查询已有任务。pending 时保留原 ticket，禁止重新生成。",
            json!({"ticket":{"type":"string"}}),
            &["ticket"]
        ),
        tool(
            "koda_history",
            "返回最近十条本机任务，不含密钥、提示词和远端链接。",
            json!({}),
            &[]
        )
    ])
}
pub(crate) fn approve(c: &Config, i: &Input) -> bool {
    let k = i.kind;
    let text = format!(
        "{}  ·  {}\n{}  /  {}\n{}\n输出目录　{}\n上传图片　{}\n\n{}\n\n渠道可能收费。只提交本次任务？取消不会切换渠道。",
        k.label(),
        i.spec(c),
        c.active(k).label(),
        c.lane(k).model,
        c.endpoint(k),
        c.output.display(),
        i.image
            .as_ref()
            .map(|v| v.display().to_string())
            .unwrap_or_else(|| "无".to_owned()),
        if i.text.chars().count() > 500 {
            format!(
                "{}…（共 {} 字符，请在对话中核对全文）",
                i.text.chars().take(480).collect::<String>(),
                i.text.chars().count()
            )
        } else {
            i.text.clone()
        }
    );
    let wide = |s: &str| s.encode_utf16().chain([0u16]).collect::<Vec<_>>();
    let caption = wide("Koda Relay · 确认本次云端提交");
    let message = wide(&text);
    // SAFETY: both UTF-16 slices are NUL terminated and live until the modal returns.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            caption.as_ptr(),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
        ) == IDYES
    }
}
fn call(s: &Store, name: &str, mut args: Value) -> Result<Value> {
    let c = s.load()?;
    if name != "koda_create" && name != "koda_check" {
        ensure!(
            args.is_null() || args.as_object().is_some_and(|m| m.is_empty()),
            "此工具不接收额外参数。"
        );
    }
    match name {
        "koda_routes" => Ok(cli::status(s, &c)),
        "koda_models" => {
            ensure!(!c.official, "已切到 Koda 官方，请先切回个人渠道。");
            let media = crate::magpie::Gateway::connect()?.catalog()?;
            Ok(
                json!({"provider":"magpie","submitted":false,"images":media.images,"videos":media.videos,"poll":media.poll}),
            )
        }
        "koda_settings" => {
            cli::open_panel()?;
            Ok(json!({"opened":true,"next":"等用户保存后再读渠道。"}))
        }
        "koda_check" => {
            ensure!(
                args.as_object()
                    .is_some_and(|m| m.len() == 1 && m.contains_key("ticket")),
                "只接受原任务号。"
            );
            Ok(task::query(s, &c, serde_json::from_value(args["ticket"].take())?)?.public())
        }
        "koda_history" => Ok(Value::Array(
            task::history(s)?
                .iter()
                .take(10)
                .map(|x| x.public())
                .collect(),
        )),
        "koda_create" => {
            let opts = args.as_object_mut().context("缺少参数")?;
            let preview = opts
                .remove("preview")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let ticket = opts
                .remove("ticket")
                .map(serde_json::from_value::<Uuid>)
                .transpose()?;
            let i: Input = serde_json::from_value(args)
                .map_err(|_| anyhow::anyhow!("请检查类型、文字及其他输入参数。"))?;
            if preview {
                ensure!(
                    ticket.is_none(),
                    "预览无需传入旧票据。查询请使用 koda_check。"
                );
                return task::preview(s, &c, &i);
            }
            let ticket = ticket.context("请先预览，并在提交时传入同一个 ticket。")?;
            if let Ok(job) = task::Job::load(s, ticket) {
                let mut result = job.public();
                result["replayed"] = json!(true);
                result["submitted"] = json!(false);
                return Ok(result);
            }
            task::ticket_matches(s, &c, &i, ticket)?;
            if !approve(&c, &i) {
                return Ok(json!({"state":"cancelled","submitted":false}));
            }
            Ok(task::submit(s, &c, &i, ticket)?.public())
        }
        _ => bail!("未识别的渠道工具。"),
    }
}
fn rpc(s: &Store, req: &Value) -> Option<Value> {
    let id = req.get("id")?;
    let p = &req["params"];
    let payload = match req["method"].as_str()? {
        "initialize" => {
            let v = p["protocolVersion"]
                .as_str()
                .filter(|s| {
                    matches!(
                        *s,
                        "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
                    )
                })
                .unwrap_or("2025-11-25");
            json!({"protocolVersion":v,"capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"koda-relay","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":tools()}),
        "tools/call" => {
            let (err, body) = match call(
                s,
                p["name"].as_str().unwrap_or_default(),
                p["arguments"].clone(),
            ) {
                Ok(o) => (false, o.to_string()),
                Err(e) => (true, format!("{e} 未自动重试。")),
            };
            json!({"isError":err,"content":[{"type":"text","text":body}]})
        }
        _ => {
            return Some(
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
            );
        }
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":payload}))
}
pub fn serve(s: &Store) -> Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    loop {
        let mut buf = Vec::new();
        let n = std::io::Read::take(&mut input, 256 * 1024).read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(n < 256 * 1024, "消息过长");
        let result = match serde_json::from_slice(&buf) {
            Ok(req) => rpc(s, &req),
            Err(_) => Some(
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}),
            ),
        };
        if let Some(row) = result {
            writeln!(output, "{row}")?;
            output.flush()?
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn previews_never_submit() {
        let d = tempfile::tempdir().unwrap();
        let s = Store {
            root: d.path().into(),
            output: d.path().into(),
        };
        assert!(rpc(&s, &json!({"method":"notifications/initialized"})).is_none());
        let v = call(
            &s,
            "koda_create",
            json!({"kind":"image","text":"a","preview":"false"}),
        )
        .unwrap();
        assert_eq!(v["submitted"], false);
        assert!(task::history(&s).unwrap().is_empty());
        for arg in [
            json!({"text":"a","kind":"image","preview":false}),
            json!({"text":"a","kind":"image","url":"https://bad.example"}),
        ] {
            assert!(call(&s, "koda_create", arg).is_err())
        }
        assert_eq!(tools().as_array().unwrap().len(), 6);
    }
    #[test]
    fn handshake_and_invalid_submission_are_offline() {
        let d = tempfile::tempdir().unwrap();
        let s = Store {
            root: d.path().join("relay"),
            output: d.path().into(),
        };
        for v in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
            let resp = rpc(
                &s,
                &json!({"id":1,"method":"initialize","params":{"protocolVersion":v}}),
            )
            .unwrap();
            assert_eq!(resp["result"]["protocolVersion"], v);
        }
        let list = rpc(&s, &json!({"id":2,"method":"tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);
        assert!(call(&s, "koda_routes", json!({"key":"no"})).is_err());
        let plan = call(&s, "koda_create", json!({"kind":"image","text":"private"})).unwrap();
        assert_eq!(plan["state"], "preview");
        assert!(!plan.to_string().contains("private"));
        let wrong = json!({"kind":"image","text":"edited","preview":false,"ticket":plan["ticket"]});
        assert!(call(&s, "koda_create", wrong).is_err());
        assert!(task::history(&s).unwrap().is_empty());
    }
    #[test]
    fn public_routes_do_not_include_keys() {
        let d = tempfile::tempdir().unwrap();
        let s = Store {
            root: d.path().join("data"),
            output: d.path().into(),
        };
        let mut cfg = s.load().unwrap();
        cfg.pure = "fake-credential-for-test".into();
        cfg.lanes[0].select(Kind::Image, crate::config::Provider::PureAi);
        s.save(&mut cfg).unwrap();
        let routes = call(&s, "koda_routes", json!({})).unwrap();
        assert!(!routes.to_string().contains(&cfg.pure));
        assert_eq!(routes["automatic_fallback"], false);
        assert_eq!(routes["routes"]["image"]["model"], "gpt-image-2");
    }
}
