//! Magpie is the credential holder. Its local stdio server supplies *media* models.
//! The gateway's /v1/models list often contains only chat models.
use crate::config::{Config, Kind};
use crate::task::Input;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, sync_channel},
    time::{Duration, Instant},
};

pub struct Gateway {
    child: Child,
    input: ChildStdin,
    lines: Receiver<Value>,
    seq: u32,
}
#[derive(Default, Clone, Debug, serde::Serialize)]
pub struct Catalog {
    pub images: Vec<String>,
    pub videos: Vec<String>,
    pub poll: bool,
}

pub fn app_path() -> Result<PathBuf> {
    let dir = std::env::var_os("LOCALAPPDATA").context("缺少 LOCALAPPDATA")?;
    let path = PathBuf::from(dir).join("Programs/magpie/magpie.com");
    ensure!(
        path.is_file(),
        "未找到 Magpie。请确认已为当前 Windows 用户安装喜鹊。"
    );
    Ok(path)
}
impl Gateway {
    pub fn connect() -> Result<Self> {
        let path = app_path()?;
        let mut child = Command::new(&path)
            .args(["mcp", "image"])
            .current_dir(path.parent().context("Magpie 目录无效")?)
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("无法启动 Magpie 媒体连接器")?;
        let out = child.stdout.take().context("缺少 Magpie 输出")?;
        let input = child.stdin.take().context("缺少 Magpie 输入")?;
        let (tx, rx) = sync_channel(8);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(out);
            loop {
                let mut bytes = Vec::new();
                let mut limited = std::io::Read::take(&mut reader, 40 * 1024 * 1024);
                match limited.read_until(b'\n', &mut bytes) {
                    Ok(0) | Err(_) => break,
                    _ => {}
                }
                if !bytes.ends_with(b"\n") {
                    break;
                }
                if let Ok(line) = serde_json::from_slice::<Value>(&bytes)
                    && tx.send(line).is_err()
                {
                    break;
                }
            }
        });
        let mut conn = Self {
            child,
            input,
            lines: rx,
            seq: 0,
        };
        conn.call(
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"koda-relay","version":env!("CARGO_PKG_VERSION")}}),
            30,
        )?;
        conn.write(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        Ok(conn)
    }
    fn write(&mut self, v: &Value) -> Result<()> {
        writeln!(self.input, "{v}")?;
        self.input.flush()?;
        Ok(())
    }
    fn call(&mut self, method: &str, params: Value, seconds: u64) -> Result<Value> {
        self.seq += 1;
        self.write(&json!({"jsonrpc":"2.0","id":self.seq,"method":method,"params":params}))?;
        let end = Instant::now() + Duration::from_secs(seconds);
        loop {
            let mut row = self
                .lines
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .map_err(|_| {
                    anyhow::anyhow!("喜鹊未及时回复或已退出。请检查原任务，勿重复下单。")
                })?;
            if row["id"] != self.seq {
                continue;
            }
            if !row["error"].is_null() || row["result"]["isError"] == true {
                // Never forward a raw provider response. It could contain signed URLs or prompts.
                let text = row.to_string().to_lowercase();
                let reason = if text.contains("quota")
                    || text.contains("balance")
                    || text.contains("credit")
                {
                    "渠道额度不足或已受限"
                } else if text.contains("401") || text.contains("unauthorized") {
                    "请在喜鹊中检查渠道授权"
                } else if text.contains("429") {
                    "上游限流"
                } else if text.contains("time") {
                    "渠道等待超时"
                } else if text.contains("403") {
                    "所选渠道没有此权限"
                } else if text.contains("502") || text.contains("503") {
                    "上游暂时不可用"
                } else {
                    "喜鹊未能完成请求，请检查渠道日志"
                };
                bail!("{reason}。未重试或转用 Koda。")
            }
            return Ok(row["result"].take());
        }
    }
    pub fn catalog(&mut self) -> Result<Catalog> {
        let r = self.call("tools/list", json!({}), 30)?;
        let mut list = Catalog::default();
        for t in r["tools"].as_array().context("喜鹊未列出工具")? {
            let models = || {
                t["inputSchema"]["properties"]["model"]["enum"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|s| {
                        !s.trim().is_empty() && s.len() <= 200 && !s.contains(char::is_control)
                    })
                    .take(1000)
                    .map(str::to_owned)
                    .collect()
            };
            match t["name"].as_str() {
                Some("generate_image") => list.images = models(),
                Some("generate_video") => list.videos = models(),
                Some("generation_result") => list.poll = true,
                _ => {}
            }
        }
        ensure!(
            !list.images.is_empty() || !list.videos.is_empty(),
            "喜鹊尚未配置任何媒体模型"
        );
        Ok(list)
    }
    pub(crate) fn generate(
        &mut self,
        config: &Config,
        request: &Input,
        path: &Path,
    ) -> Result<Value> {
        let args = Self::arguments(config, request, path, self.catalog()?)?;
        self.call("tools/call", args, 360)
    }
    // 只使用这次实时读取的目录，拒绝网关将未识别的模型回退至默认模型。
    fn arguments(config: &Config, request: &Input, path: &Path, list: Catalog) -> Result<Value> {
        ensure!(
            config.active(request.kind) == crate::config::Provider::Magpie,
            "当前未选择喜鹊。"
        );
        let model = &config.lane(request.kind).model;
        let (name, choices) = match request.kind {
            Kind::Image => ("generate_image", list.images),
            Kind::Video => ("generate_video", list.videos),
            _ => bail!("此类型不走 Magpie 媒体工具"),
        };
        ensure!(
            choices.contains(model),
            "当前 Magpie 没有列出所选模型，请在渠道设置刷新后重选。"
        );
        let mut args = json!({"model":model,"prompt":request.text,"path":path});
        if !request.size.is_empty() {
            args["size"] = json!(request.size)
        }
        match request.kind {
            Kind::Image => {
                args["n"] = json!(1);
                if !request.quality.is_empty() {
                    args["quality"] = json!(request.quality)
                }
                if let Some(pic) = &request.image {
                    args["reference_images"] = json!([pic])
                }
            }
            Kind::Video => {
                args["seconds"] = json!(request.seconds);
                if let Some(pic) = &request.image {
                    args["image"] = json!(pic)
                }
            }
            _ => unreachable!(),
        }
        Ok(json!({"name":name,"arguments":args}))
    }
    pub(crate) fn poll(&mut self, id: &str) -> Result<Value> {
        ensure!(valid_id(id), "喜鹊任务号格式异常，已停止查询。");
        self.call(
            "tools/call",
            json!({"name":"generation_result","arguments":{"id":id}}),
            110,
        )
    }
}
fn valid_id(id: &str) -> bool {
    (1..=192).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b':'))
        && !id.contains("..")
}
impl Drop for Gateway {
    fn drop(&mut self) {
        // The stdio adapter is a private child. Never stop the user's gateway itself.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
pub fn task_id(reply: &Value) -> Option<String> {
    let mut texts = Vec::new();
    for block in reply["content"].as_array().into_iter().flatten() {
        if let Some(s) = block["text"].as_str() {
            texts.push(s)
        }
    }
    let id_of = |o: &Value| {
        ["id", "job_id", "task_id", "generation_id", "generationId"]
            .iter()
            .find_map(|k| o[*k].as_str())
            .filter(|id| valid_id(id))
            .map(str::to_owned)
    };
    if let Some(id) = id_of(&reply["structuredContent"]) {
        return Some(id);
    }
    for s in texts {
        if let Ok(v) = serde_json::from_str::<Value>(s)
            && let Some(id) = id_of(&v)
        {
            return Some(id);
        }
        let parts: Vec<_> = s
            .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'))
            .collect();
        for pair in parts
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .windows(2)
        {
            let a = pair[0].to_ascii_lowercase();
            let b = pair[1].trim_matches('.');
            if matches!(
                a.as_str(),
                "id" | "job_id"
                    | "generation_id"
                    | "task_id"
                    | "generationid"
                    | "jobid"
                    | "taskid"
                    | "generation_result"
            ) && (3..=192).contains(&b.len())
                && valid_id(b)
                && !matches!(
                    b,
                    "with" | "the" | "for" | "use" | "call" | "this" | "http" | "https"
                )
            {
                return Some(b.into());
            }
        }
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn id_forms() {
        assert_eq!(
            task_id(&json!({"content":[{"text":"Job ID: abc-123"}]})).as_deref(),
            Some("abc-123")
        );
        assert_eq!(
            task_id(&json!({"structuredContent":{"id":"42"}})).as_deref(),
            Some("42")
        );
        assert_eq!(
            task_id(&json!({"content":[{"text":"{\"id\":\"job-9\"}"}]})).as_deref(),
            Some("job-9")
        );
        assert!(task_id(&json!({"content":[]})).is_none());
        assert!(
            task_id(&json!({"structuredContent":{"id":"https://example.org/key?x=a"}})).is_none()
        );
    }
    #[test]
    fn pinned_model_and_single_picture_only() {
        let mut c = Config::defaults(std::env::temp_dir());
        let mut i = Input::new(Kind::Image);
        i.text = "contract test".into();
        i.size = "1024x1024".into();
        i.quality = "low".into();
        i.image = Some(std::env::temp_dir().join("example.png"));
        let file = c.output.join("check.png");
        let mut list = Catalog::default();
        list.images.push("other/default".into());
        assert!(Gateway::arguments(&c, &i, &file, list.clone()).is_err());
        list.images.push("pureai/gpt-image-2".into());
        let args = Gateway::arguments(&c, &i, &file, list.clone()).unwrap();
        assert_eq!(args["name"], "generate_image");
        assert_eq!(
            args["arguments"],
            json!({"model":"pureai/gpt-image-2","n":1,"prompt":i.text,
            "size":i.size,"quality":"low","path":file,"reference_images":[i.image]})
        );
        c.official = true;
        assert!(Gateway::arguments(&c, &i, &file, list).is_err());
    }
}
