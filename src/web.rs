//! Direct HTTPS adapters are opt-in. Only an explicit Magpie selection can use
//! the fixed loopback URL; Koda's private endpoints are never contacted.
use crate::{
    config::{Config, Kind, Provider, validate_base},
    task::{Input, Job, State, save_bytes},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Url,
    blocking::{Client, Response},
};
use serde_json::{Value, json};
use std::{io::Read, time::Duration};

fn client() -> Result<Client> {
    Client::builder()
        .user_agent(concat!("KodaRelay/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(240))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .build()
        .context("无法建立 HTTPS 客户端")
}
fn get_bytes(resp: reqwest::Result<Response>, limit: u64) -> Result<Vec<u8>> {
    let resp = resp.map_err(|_| anyhow::anyhow!("网络中断或超时，提交状态未知。"))?;
    let status = resp.status();
    ensure!(
        status.is_success(),
        "接口返回 HTTP {}，未重试。",
        status.as_u16()
    );
    if let Some(n) = resp.content_length() {
        ensure!(n <= limit, "响应超过上限，请到渠道取回素材。")
    }
    let mut buf = vec![];
    resp.take(limit + 1)
        .read_to_end(&mut buf)
        .context("读取响应失败")?;
    ensure!((buf.len() as u64) <= limit, "响应超出限制。");
    Ok(buf)
}
/// Read an OpenAI-compatible model catalog. This is a GET request and never
/// creates a generation task. Providers can omit this endpoint, so manual IDs
/// remain available in the desktop panel.
pub fn catalog(c: &Config, k: Kind) -> Result<Vec<String>> {
    let provider = c.active(k);
    let base = c.endpoint(k);
    match provider {
        Provider::Magpie if matches!(k, Kind::Speech | Kind::Describe) => {
            ensure!(c.magpie_port != 0, "请先检查本机端口。");
        }
        Provider::Compatible | Provider::PureAi | Provider::Agnes => {
            validate_base(&base)?;
            ensure!(!c.key(k).is_empty(), "请在面板中配置此服务的密钥。");
        }
        _ => bail!("当前通道不提供 HTTP 模型目录。"),
    }
    let mut request = client()?.get(format!("{base}/models"));
    if !c.key(k).is_empty() {
        request = request.bearer_auth(c.key(k));
    }
    let bytes = get_bytes(request.send(), 4 * 1024 * 1024)?;
    let value: Value =
        serde_json::from_slice(&bytes).context("服务没有返回 OpenAI 兼容的模型列表。")?;
    let mut models = Vec::new();
    if let Some(rows) = value["data"].as_array() {
        for row in rows.iter().take(500) {
            if let Some(id) = row["id"].as_str()
                && !id.trim().is_empty()
                && id.len() <= 200
                && !id.chars().any(char::is_control)
                && !models.iter().any(|existing| existing == id)
            {
                models.push(id.to_owned());
            }
        }
    }
    ensure!(
        !models.is_empty(),
        "{} 未提供可用模型。可手动填写模型 ID。",
        provider.label()
    );
    Ok(models)
}
fn download(url: &str) -> Result<Vec<u8>> {
    let u = Url::parse(url).context("渠道返回无效的素材地址")?;
    ensure!(
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.port_or_known_default() == Some(443),
        "只接收 HTTPS 下载地址。"
    );
    let host = u.domain().context("素材地址需要域名")?;
    ensure!(
        host.contains('.')
            && !host.ends_with('.')
            && !host.ends_with(".local")
            && !host.ends_with(".localhost"),
        "只接收公共素材域名。"
    );
    use std::net::ToSocketAddrs;
    let addr = (host, 443)
        .to_socket_addrs()?
        .find(|a| match a.ip() {
            std::net::IpAddr::V4(ip) => {
                !ip.is_private()
                    && !ip.is_loopback()
                    && !ip.is_link_local()
                    && !ip.is_unspecified()
                    && !ip.is_broadcast()
                    && !ip.is_multicast()
                    && !ip.is_documentation()
                    && ip.octets()[0] != 0
                    && ip.octets()[0] < 224
                    && !(ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]))
            }
            std::net::IpAddr::V6(ip) => (ip.segments()[0] & 0xe000) == 0x2000,
        })
        .context("下载地址不是可用的公共地址。")?;
    // A distinct, unauthenticated download client never forwards the API credential.
    let dl = Client::builder()
        .https_only(true)
        .resolve(host, addr)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(180))
        .retry(reqwest::retry::never())
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("无法打开素材下载连接")?;
    get_bytes(dl.get(u).send(), 256 * 1024 * 1024)
}
fn picture(i: &Input) -> Result<String> {
    let path = i.image.as_ref().context("缺少参考图片")?;
    let data = std::fs::read(path)?;
    ensure!(data.len() <= 12 * 1024 * 1024, "参考图过大。");
    let format = image::guess_format(&data)?;
    Ok(format!(
        "data:{};base64,{}",
        format.to_mime_type(),
        STANDARD.encode(data)
    ))
}
/// 将请求构造与发包分开。离线回归测试不需要任何真实凭据。
fn payload(c: &Config, i: &Input) -> Result<(&'static str, Value)> {
    let k = i.kind;
    let l = c.lane(k);
    let mut data = json!({"model":l.model});
    let endpoint = match k {
        Kind::Image => {
            data["prompt"] = json!(i.text);
            if l.provider == Provider::Agnes {
                data["size"] = json!("2K");
                data["extra_body"] = json!({"response_format":"url"});
                if !i.size.is_empty() {
                    data["ratio"] = json!(i.size)
                }
                if i.image.is_some() {
                    data["extra_body"]["image"] = json!([picture(i)?]);
                }
            } else {
                data["size"] = json!(if i.size.is_empty() {
                    "1024x1024"
                } else {
                    &i.size
                });
                data["n"] = json!(1);
                if !i.quality.is_empty() {
                    data["quality"] = json!(i.quality)
                }
            }
            "images/generations"
        }
        Kind::Video => {
            ensure!(l.provider == Provider::Agnes, "该视频接口未配置。");
            data["prompt"] = json!(i.text);
            data["mode"] = json!("text");
            data["size"] = json!("720P");
            data["seconds"] = json!(i.seconds.to_string());
            data["aspect_ratio"] = json!(if i.size.is_empty() { "16:9" } else { &i.size });
            ensure!(
                i.image.is_none(),
                "Agnes 首帧需要公开 URL，本机首帧请选 Magpie。"
            );
            "videos"
        }
        Kind::Music => {
            ensure!(
                l.provider == Provider::Compatible,
                "请配置兼容 MiniMax 音乐协议的服务。"
            );
            data["prompt"] = json!(i.text);
            data["is_instrumental"] = json!(true);
            data["stream"] = json!(false);
            data["output_format"] = json!("url");
            data["audio_setting"] = json!({"sample_rate":44100,"bitrate":256000,"format":"mp3"});
            "music_generation"
        }
        Kind::Speech => {
            data["input"] = json!(i.text);
            data["voice"] = json!(l.voice);
            data["response_format"] = json!("mp3");
            "audio/speech"
        }
        Kind::Describe => {
            data["stream"] = json!(false);
            data["messages"] = json!([{"role":"user","content":[
                {"type":"text","text":i.text},{"type":"image_url","image_url":{"url":picture(i)?}}]}]);
            "chat/completions"
        }
    };
    Ok((endpoint, data))
}
pub(crate) fn submit(c: &Config, i: &Input, j: &mut Job) -> Result<()> {
    let k = i.kind;
    c.check(k)?;
    let base = c.endpoint(k);
    if c.active(k) != Provider::Magpie {
        validate_base(&base)?;
    } else {
        ensure!(
            matches!(k, Kind::Speech | Kind::Describe),
            "媒体必须通过 Magpie MCP。"
        );
    }
    let (endpoint, data) = payload(c, i)?;
    let mut req = client()?.post(format!("{base}/{endpoint}")).json(&data);
    if !c.key(k).is_empty() {
        req = req.bearer_auth(c.key(k))
    }
    let bytes = get_bytes(req.send(), 48 * 1024 * 1024)?;
    if k == Kind::Speech {
        return save_bytes(j, &bytes);
    }
    let v: Value = serde_json::from_slice(&bytes).context("没有收到可识别的 JSON。")?;
    match k {
        Kind::Image => {
            let row = &v["data"][0];
            let image = if let Some(s) = row["b64_json"].as_str() {
                STANDARD.decode(s).context("图片数据损坏。")?
            } else {
                download(row["url"].as_str().context("未返回图片地址")?)?
            };
            save_bytes(j, &image)
        }
        Kind::Video => {
            let id = v["video_id"].as_str().context("未返回视频任务号")?;
            ensure!(
                id.len() <= 256 && !id.is_empty() && !id.contains(char::is_control),
                "任务号异常。"
            );
            j.remote = Some(id.to_owned());
            j.state = State::Pending;
            j.detail = "已提交，稍后查询原任务。".into();
            Ok(())
        }
        Kind::Describe => save_bytes(
            j,
            v["choices"][0]["message"]["content"]
                .as_str()
                .context("未返回画面描述")?
                .as_bytes(),
        ),
        Kind::Music => {
            ensure!(
                v["base_resp"]["status_code"].as_i64() == Some(0)
                    && v["data"]["status"].as_i64() == Some(2),
                "音乐服务没有返回完成状态，请核对原任务。"
            );
            let url = v["data"]["audio"].as_str().context("缺少音频下载地址")?;
            save_bytes(j, &download(url)?)
        }
        Kind::Speech => unreachable!(),
    }
}
pub fn query(c: &Config, j: &Job) -> Result<()> {
    c.check(j.kind)?;
    let base = c.endpoint(j.kind);
    validate_base(&base)?;
    // Agnes 文档将查询放在 /agnesapi，创建任务才使用 /v1/videos。
    let query_root = base.strip_suffix("/v1").unwrap_or(&base);
    let req = client()?
        .get(format!("{query_root}/agnesapi"))
        .bearer_auth(c.key(j.kind))
        .query(&[
            ("video_id", j.remote.as_deref().context("缺少视频任务号")?),
            ("model_name", j.model.as_str()),
        ]);
    let v: Value = serde_json::from_slice(&get_bytes(req.send(), 1024 * 1024)?)?;
    match v["status"].as_str() {
        Some("completed" | "succeeded") => {
            save_bytes(j, &download(v["url"].as_str().context("未提供下载地址")?)?)
        }
        Some("failed" | "cancelled" | "canceled") => bail!("渠道已停止该任务。"),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Kind, Provider};

    #[test]
    fn agnes_query_uses_configured_base() {
        let mut config = Config::defaults(std::env::temp_dir());
        config.lanes[Kind::Video.index()].provider = Provider::Agnes;
        config.agnes_base = "https://custom.example/v1".into();
        assert_eq!(config.endpoint(Kind::Video), "https://custom.example/v1");
    }

    #[test]
    fn public_download_rejects_non_public_urls() {
        for url in [
            "http://example.com/a",
            "https://127.0.0.1/a",
            "https://example.local/a",
        ] {
            assert!(download(url).is_err());
        }
    }
    #[test]
    fn image_requests_are_single_and_uncredentialed_in_json() {
        let mut c = Config::defaults(std::env::temp_dir());
        c.pure = "fake-credential".into();
        let mut i = Input::new(Kind::Image);
        i.text = "local contract only".into();
        c.lanes[0].select(i.kind, Provider::PureAi);
        let (path, data) = payload(&c, &i).unwrap();
        assert_eq!(path, "images/generations");
        assert_eq!(data["n"], 1);
        assert_eq!(data["size"], "1024x1024");
        assert_eq!(data["model"], "gpt-image-2");
        assert!(!data.to_string().contains(&c.pure));
        c.lanes[0].select(i.kind, Provider::Agnes);
        i.size = "16:9".into();
        let (_, data) = payload(&c, &i).unwrap();
        assert_eq!(data["size"], "2K");
        assert_eq!(data["ratio"], "16:9");
        assert_eq!(data["extra_body"]["response_format"], "url");
    }
}
