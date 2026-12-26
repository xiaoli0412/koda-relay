//! Paid work has exactly one submission path. A job is reserved before network I/O.
//! A timeout is an unknown outcome, not permission to submit again.
use crate::{
    config::{Config, Kind, Provider, Store, atomic},
    magpie::{self, Gateway},
    web,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration as ChronoDuration, Local};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub kind: Kind,
    pub text: String,
    #[serde(default)]
    pub image: Option<PathBuf>,
    #[serde(default)]
    pub size: String,
    #[serde(default)]
    pub quality: String,
    #[serde(default = "duration")]
    pub seconds: u8,
}
fn duration() -> u8 {
    5
}
impl Input {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            text: String::new(),
            image: None,
            size: String::new(),
            quality: String::new(),
            seconds: 5,
        }
    }
    pub fn validate(&self, c: &Config) -> Result<()> {
        c.check(self.kind)?;
        ensure!(
            !self.text.trim().is_empty()
                && self.text.chars().count() <= 6000
                && !self.text.contains('\0'),
            "请输入 1–6000 个字符。"
        );
        let p = c.active(self.kind);
        if let Some(path) = &self.image {
            ensure!(self.kind != Kind::Speech, "配音只接受文本。");
            ensure!(
                self.kind != Kind::Image || matches!(p, Provider::Magpie | Provider::Agnes),
                "直连文生图不接受参考图。请切换到喜鹊或 Agnes。"
            );
            ensure!(
                path.is_absolute()
                    && !path.to_string_lossy().starts_with(r"\\")
                    && !path.to_string_lossy().chars().skip(2).any(|ch| ch == ':'),
                "参考图应为本机文件。"
            );
            ensure!(
                path.is_file() && !path.is_symlink() && path.metadata()?.len() <= 12 * 1024 * 1024,
                "参考图需为本机普通文件，最大 12 MB。"
            );
            let (w, h) = inspect_image(path)?;
            ensure!((w as u64) * (h as u64) <= 40_000_000, "参考图像素过大。");
        } else {
            ensure!(self.kind != Kind::Describe, "单帧描述需要一张图片。");
        }
        ensure!(
            matches!(
                self.size.as_str(),
                "" | "16:9"
                    | "9:16"
                    | "1:1"
                    | "3:4"
                    | "4:3"
                    | "2:3"
                    | "3:2"
                    | "1024x1024"
                    | "1536x1024"
                    | "1024x1536"
            ),
            "不支持的尺寸。"
        );
        ensure!(
            matches!(
                self.quality.as_str(),
                "" | "low" | "medium" | "high" | "auto"
            ),
            "不支持的质量档位。"
        );
        if self.kind == Kind::Video {
            ensure!((4..=12).contains(&self.seconds), "时长应为 4–12 秒。");
            ensure!(!self.size.contains('x'), "视频需使用画面比例。")
        }
        if self.kind == Kind::Image && p == Provider::Agnes {
            ensure!(!self.size.contains('x'), "Agnes 请填写画面比例。");
        }
        if self.kind == Kind::Image && matches!(p, Provider::Compatible | Provider::PureAi) {
            ensure!(!self.size.contains(':'), "此渠道请填像素尺寸。");
        }
        Ok(())
    }
    pub fn spec(&self, c: &Config) -> String {
        let size = if self.size.is_empty() {
            "默认尺寸"
        } else {
            &self.size
        };
        match self.kind {
            Kind::Image => format!(
                "1 张 · {size} · {}",
                if c.active(self.kind) == Provider::Agnes {
                    "2K"
                } else if self.quality.is_empty() {
                    "默认质量"
                } else {
                    &self.quality
                }
            ),
            Kind::Video => format!("{} 秒 · {size}", self.seconds),
            Kind::Speech => format!(
                "{} 字符 · {}",
                self.text.chars().count(),
                c.lane(self.kind).voice
            ),
            Kind::Describe => "1 张图片 · 单帧".into(),
        }
    }
    pub fn plan(&self, c: &Config) -> Result<Value> {
        self.validate(c)?;
        Ok(
            json!({"state":"preview","submitted":false,"kind":self.kind,"provider":c.active(self.kind),
            "model":c.lane(self.kind).model,"spec":self.spec(c),"reference":self.image.is_some(),
            "approval":"提交前须本机逐笔确认。实际价格以渠道为准。"}),
        )
    }
}

const PREVIEW_TICKET_TTL_MINUTES: i64 = 15;

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct PreviewTicket {
    version: u8,
    ticket: Uuid,
    created: DateTime<Local>,
    expires: DateTime<Local>,
    config_revision: u64,
    kind: Kind,
    provider: Provider,
    model: String,
    fingerprint: String,
    consumed: bool,
}

#[derive(Serialize)]
struct Binding<'a> {
    version: u8,
    config_revision: u64,
    kind: Kind,
    provider: Provider,
    model: &'a str,
    endpoint: String,
    output: &'a Path,
    input: &'a Input,
    reference_sha256: Option<String>,
}

/// A request fingerprint binds the preview to the exact route, model, output
/// folder, text, options and reference image content. Only the digest is saved.
pub fn binding_fingerprint(c: &Config, input: &Input) -> Result<String> {
    let reference_sha256 = input.image.as_ref().map(file_sha256).transpose()?;
    let binding = Binding {
        version: 1,
        config_revision: c.revision,
        kind: input.kind,
        provider: c.active(input.kind),
        model: &c.lane(input.kind).model,
        endpoint: c.endpoint(input.kind),
        output: &c.output,
        input,
        reference_sha256,
    };
    let bytes = serde_json::to_vec(&binding)?;
    let digest = Sha256::digest(bytes);
    Ok(format!("{digest:x}"))
}

fn file_sha256(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).context("无法读取参考图片")?;
    let size = file.metadata()?.len();
    ensure!(size <= 12 * 1024 * 1024, "参考图片超过 12 MB。");
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn ticket_path(s: &Store, ticket: Uuid) -> PathBuf {
    s.root.join("tickets").join(format!("{ticket}.json"))
}

fn load_ticket(s: &Store, ticket: Uuid) -> Result<PreviewTicket> {
    let path = ticket_path(s, ticket);
    let value: PreviewTicket = serde_json::from_slice(
        &fs::read(&path).with_context(|| format!("未找到预览票据 {ticket}"))?,
    )
    .context("预览票据格式无效，已拒绝提交")?;
    ensure!(value.ticket == ticket, "预览票据编号不一致");
    ensure!(value.version == 1, "预览票据版本不兼容");
    Ok(value)
}

fn verify_ticket(s: &Store, c: &Config, input: &Input, ticket: Uuid) -> Result<PreviewTicket> {
    let value = load_ticket(s, ticket)?;
    ensure!(
        !value.consumed,
        "此预览票据已经消费，请使用原任务号查询结果"
    );
    ensure!(Local::now() <= value.expires, "预览票据已过期，请重新预览");
    ensure!(
        s.load()?.revision == c.revision,
        "设置已更改，请重新预览渠道和参数"
    );
    ensure!(
        value.config_revision == c.revision,
        "设置已更改，请重新预览渠道和参数"
    );
    ensure!(value.kind == input.kind, "票据与素材类型不匹配");
    ensure!(
        value.provider == c.active(input.kind) && value.model == c.lane(input.kind).model,
        "票据与当前渠道或模型不匹配"
    );
    ensure!(
        value.fingerprint == binding_fingerprint(c, input)?,
        "参数或参考图片已变化，请重新预览"
    );
    Ok(value)
}

fn consume_ticket(s: &Store, mut ticket: PreviewTicket) -> Result<()> {
    ticket.consumed = true;
    atomic(
        &ticket_path(s, ticket.ticket),
        &serde_json::to_vec_pretty(&ticket)?,
    )
}

/// Persist a preview before any provider call. The returned ticket is the only
/// authority accepted by the paid submission path.
pub fn preview(s: &Store, c: &Config, input: &Input) -> Result<Value> {
    input.validate(c)?;
    let ticket = Uuid::new_v4();
    let created = Local::now();
    let expires = created + ChronoDuration::minutes(PREVIEW_TICKET_TTL_MINUTES);
    let record = PreviewTicket {
        version: 1,
        ticket,
        created,
        expires,
        config_revision: c.revision,
        kind: input.kind,
        provider: c.active(input.kind),
        model: c.lane(input.kind).model.clone(),
        fingerprint: binding_fingerprint(c, input)?,
        consumed: false,
    };
    fs::create_dir_all(s.root.join("tickets"))?;
    atomic(
        &ticket_path(s, ticket),
        &serde_json::to_vec_pretty(&record)?,
    )?;
    let mut plan = input.plan(c)?;
    plan["ticket"] = json!(ticket);
    plan["expires"] = json!(expires);
    Ok(plan)
}

/// Check a ticket before showing the final confirmation dialog.
pub fn ticket_matches(s: &Store, c: &Config, input: &Input, ticket: Uuid) -> Result<()> {
    if job_path(s, ticket).try_exists()? {
        return Ok(());
    }
    verify_ticket(s, c, input, ticket).map(|_| ())
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Sending,
    Pending,
    Saved,
    Unknown,
}
impl State {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Sending => "已登记",
            Self::Pending => "处理中",
            Self::Saved => "已保存",
            Self::Unknown => "需核对",
        }
    }
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Job {
    pub ticket: Uuid,
    pub created: DateTime<Local>,
    pub kind: Kind,
    pub provider: Provider,
    pub model: String,
    pub state: State,
    pub spec: String,
    pub path: PathBuf,
    pub remote: Option<String>,
    pub detail: String,
    #[serde(default)]
    pub bytes: u64,
}
impl Job {
    pub fn public(&self) -> Value {
        let mut data = json!({"state":self.state,"ticket":self.ticket,"kind":self.kind,"provider":self.provider,
            "model":self.model,"detail":self.detail,"bytes":self.bytes,"created":self.created});
        if self.state == State::Saved {
            data["path"] = json!(self.path);
            data["file_exists"] = json!(self.path.is_file())
        }
        data
    }
    fn record(&self, store: &Store) -> Result<()> {
        atomic(
            &job_path(store, self.ticket),
            &serde_json::to_vec_pretty(self)?,
        )
    }
    fn reserve(c: &Config, i: &Input, ticket: Uuid) -> Self {
        let ext = match i.kind {
            Kind::Image => "png",
            Kind::Speech => "mp3",
            Kind::Video => "mp4",
            Kind::Describe => "txt",
        };
        let created = Local::now();
        let path = c.output.join(format!(
            "relay-{}-{}.{ext}",
            created.format("%Y%m%d-%H%M%S"),
            &ticket.simple().to_string()[..14]
        ));
        Self {
            ticket,
            created,
            kind: i.kind,
            provider: c.active(i.kind),
            model: c.lane(i.kind).model.clone(),
            state: State::Sending,
            spec: i.spec(c),
            path,
            remote: None,
            detail: "尚无最终回执。中断时先核对渠道记录，不要再次下单。".into(),
            bytes: 0,
        }
    }
    pub fn load(s: &Store, t: Uuid) -> Result<Self> {
        let j: Self = serde_json::from_slice(&fs::read(job_path(s, t)).context("未找到任务编号")?)?;
        ensure!(j.ticket == t, "任务编号不一致");
        Ok(j)
    }
    fn accept(&mut self) -> Result<()> {
        let n = self.path.metadata()?.len();
        ensure!(n > 0 && n <= 256 * 1024 * 1024, "素材为空或超过接收限制。");
        let mut head = [0u8; 24];
        let read = fs::File::open(&self.path)?.read(&mut head)?;
        let (ext, detail) = match self.kind {
            Kind::Image => {
                let (w, h) = inspect_image(&self.path)?;
                let ext = match image::guess_format(&head[..read])? {
                    image::ImageFormat::Png => "png",
                    image::ImageFormat::Jpeg => "jpg",
                    image::ImageFormat::WebP => "webp",
                    _ => bail!("返回的图片格式不支持。"),
                };
                (ext, format!("{} × {}  ·  {}", w, h, ext.to_uppercase()))
            }
            Kind::Video => {
                ensure!(&head[4..8] == b"ftyp", "未收到可识别的 MP4 容器。");
                ("mp4", "MP4 · 请在项目中核对时长及音轨".into())
            }
            Kind::Speech => {
                if head.starts_with(b"RIFF") && &head[8..12] == b"WAVE" {
                    ("wav", "WAV".into())
                } else if head.starts_with(b"ID3") || head[0] == 255 && head[1] & 224 == 224 {
                    ("mp3", "MP3".into())
                } else {
                    bail!("未收到二进制 MP3 或 WAV。")
                }
            }
            Kind::Describe => {
                ensure!(
                    n < 2 * 1024 * 1024 && !fs::read_to_string(&self.path)?.trim().is_empty(),
                    "描述内容为空。"
                );
                ("txt", "UTF-8 · 单帧描述".into())
            }
        };
        let dest = self.path.with_extension(ext);
        if dest != self.path {
            ensure!(!dest.exists(), "目标已存在。");
            fs::rename(&self.path, &dest)?;
            self.path = dest;
        }
        self.state = State::Saved;
        self.detail = detail;
        self.bytes = n;
        Ok(())
    }
    fn outcome(&mut self, s: &Store, result: Result<()>) -> Result<Self> {
        if let Err(e) = result {
            self.state = if self.remote.is_some() {
                State::Pending
            } else {
                State::Unknown
            };
            self.detail = format!("{} 先查原记录，勿重复提交。", e);
        }
        self.record(s)?;
        Ok(self.clone())
    }
}
pub fn inspect_image(path: &Path) -> Result<(u32, u32)> {
    let img = image::ImageReader::open(path)?.with_guessed_format()?;
    let (w, h) = img.into_dimensions().context("图片头无效")?;
    ensure!(
        (w as u64) * (h as u64) <= 48_000_000 && w > 0 && h > 0,
        "图片尺寸异常。"
    );
    image::ImageReader::open(path)?
        .with_guessed_format()?
        .decode()
        .context("图片无法完整解码")?;
    Ok((w, h))
}
fn job_path(s: &Store, id: Uuid) -> PathBuf {
    s.root.join("jobs").join(format!("{id}.json"))
}
pub fn history(s: &Store) -> Result<Vec<Job>> {
    let dir = s.root.join("jobs");
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut jobs = Vec::new();
    for p in fs::read_dir(dir)?.flatten() {
        if let Some(stem) = p.path().file_stem().and_then(|s| s.to_str())
            && let Ok(id) = Uuid::parse_str(stem)
            && let Ok(j) = Job::load(s, id)
        {
            jobs.push(j)
        }
    }
    jobs.sort_by_key(|j| std::cmp::Reverse(j.created));
    Ok(jobs)
}
pub fn save_bytes(j: &Job, b: &[u8]) -> Result<()> {
    let parent = j.path.parent().context("素材目录不可用")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(b)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&j.path)
        .context("文件已存在或写入失败")?;
    Ok(())
}

/// Inspect an existing local image without contacting Magpie, a provider, or
/// any remote service. With no path, the newest image in the relay output
/// folder is selected.
pub fn image_check(s: &Store, requested: Option<&Path>) -> Result<Value> {
    let path = match requested {
        Some(path) => path.to_owned(),
        None => {
            let mut candidates = Vec::new();
            if s.output.is_dir() {
                for entry in fs::read_dir(&s.output)?.flatten() {
                    let path = entry.path();
                    if path.is_file()
                        && matches!(
                            path.extension()
                                .and_then(|v| v.to_str())
                                .map(str::to_ascii_lowercase)
                                .as_deref(),
                            Some("png" | "jpg" | "jpeg" | "webp")
                        )
                    {
                        candidates.push(path);
                    }
                }
            }
            candidates
                .into_iter()
                .filter_map(|path| {
                    let modified = path.metadata().ok()?.modified().ok()?;
                    Some((modified, path))
                })
                .max_by_key(|(modified, _)| *modified)
                .map(|(_, path)| path)
                .context("输出目录没有可核验的已有图片，请提供图片绝对路径")?
        }
    };
    ensure!(
        path.is_absolute() && !path.to_string_lossy().starts_with(r"\\"),
        "图片路径必须是本机绝对路径"
    );
    ensure!(
        path.is_file() && !path.is_symlink(),
        "图片必须是本机普通文件"
    );
    let bytes = fs::read(&path).context("无法读取本机图片")?;
    ensure!(bytes.len() <= 256 * 1024 * 1024, "图片超过 256 MB");
    let format = image::guess_format(&bytes).context("图片格式无法识别")?;
    ensure!(
        matches!(
            format,
            image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP
        ),
        "仅支持 PNG、JPEG 或 WebP 图片"
    );
    let (width, height) = inspect_image(&path)?;
    let digest = Sha256::digest(&bytes);
    Ok(json!({
        "path": path,
        "format": format!("{format:?}"),
        "width": width,
        "height": height,
        "bytes": bytes.len(),
        "sha256": format!("{digest:x}"),
        "decoded": true,
        "submitted": false,
        "network": false,
        "note": "只读核验，没有再次发起图片生成"
    }))
}
fn accept_mag(j: &mut Job, reply: &Value) -> Result<()> {
    if j.path.is_file() {
        return j.accept();
    }
    if let Some(id) = magpie::task_id(reply) {
        j.remote = Some(id)
    }
    ensure!(
        j.remote.is_some(),
        "没有取得喜鹊文件或任务号，请在 Magpie 核对原任务。"
    );
    j.state = State::Pending;
    j.detail = "等候喜鹊返回，请查原任务。".into();
    Ok(())
}
/// Called only after an explicit user confirmation. The same ticket cannot order twice.
pub fn submit(s: &Store, c: &Config, r: &Input, ticket: Uuid) -> Result<Job> {
    let _guard = s.lock("submit")?;
    if job_path(s, ticket).try_exists()? {
        return Job::load(s, ticket);
    }
    let preview = verify_ticket(s, c, r, ticket)?;
    r.validate(c)?;
    fs::create_dir_all(&c.output)?;
    let mut j = Job::reserve(c, r, ticket);
    ensure!(!j.path.try_exists()?, "目标路径已存在。");
    j.record(s)?;
    // The reservation is durable before consumption. A crash after this point
    // can only return the same job, never create a second provider request.
    consume_ticket(s, preview)?;
    let result = (|| -> Result<()> {
        if j.provider == Provider::Magpie && matches!(j.kind, Kind::Image | Kind::Video) {
            let mut conn = Gateway::connect()?;
            let v = conn.generate(c, r, &j.path)?;
            accept_mag(&mut j, &v)?;
            j.record(s)?;
            // Keep the same adapter alive during short jobs. Long jobs are resumable.
            let start = Instant::now();
            while j.state == State::Pending && start.elapsed() < Duration::from_secs(45) {
                std::thread::sleep(Duration::from_secs(4));
                let result = conn.poll(j.remote.as_deref().context("缺少任务号")?)?;
                accept_mag(&mut j, &result)?;
            }
        } else {
            web::submit(c, r, &mut j)?;
            if j.remote.is_none() {
                j.accept()?
            }
        }
        Ok(())
    })();
    j.outcome(s, result)
}
pub fn query(s: &Store, c: &Config, id: Uuid) -> Result<Job> {
    let _guard = s.lock("submit")?;
    let mut j = Job::load(s, id)?;
    if j.state == State::Saved {
        return Ok(j);
    }
    ensure!(
        j.provider == c.active(j.kind) && j.model == c.lane(j.kind).model,
        "请切回原渠道和原模型再查。"
    );
    let result = (|| -> Result<()> {
        if j.path.is_file() {
            return j.accept();
        }
        let remote = j
            .remote
            .as_deref()
            .context("暂无渠道任务号，先到服务商核对。")?;
        if j.provider == Provider::Magpie {
            let v = Gateway::connect()?.poll(remote)?;
            accept_mag(&mut j, &v)?;
        } else if j.provider == Provider::Agnes && j.kind == Kind::Video {
            web::query(c, &j)?;
            if j.path.exists() {
                j.accept()?
            }
        }
        Ok(())
    })();
    j.outcome(s, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persisted_reservation_blocks_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store {
            root: dir.path().into(),
            output: dir.path().into(),
        };
        let c = s.load().unwrap();
        let mut i = Input::new(Kind::Image);
        i.text = "private test prompt".into();
        let id = Uuid::new_v4();
        let j = Job::reserve(&c, &i, id);
        j.record(&s).unwrap();
        assert_eq!(submit(&s, &c, &i, id).unwrap().state, State::Sending);
        assert!(
            !fs::read_to_string(job_path(&s, id))
                .unwrap()
                .contains(&i.text)
        );
        assert_eq!(history(&s).unwrap().len(), 1)
    }
    #[test]
    fn mode_blocks_billing() {
        let mut c = Config::defaults("C:/temp".into());
        let mut i = Input::new(Kind::Image);
        i.text = "sample".into();
        assert_eq!(i.plan(&c).unwrap()["submitted"], false);
        c.official = true;
        assert!(i.plan(&c).is_err());
    }
    #[test]
    fn no_clobber_or_fake_png() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::defaults(dir.path().into());
        let mut j = Job::reserve(&c, &Input::new(Kind::Image), Uuid::new_v4());
        save_bytes(&j, b"not a picture").unwrap();
        assert!(j.accept().is_err());
        assert!(save_bytes(&j, b"another").is_err())
    }
    #[test]
    fn preview_ticket_binds_request_parameters() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store {
            root: dir.path().into(),
            output: dir.path().into(),
        };
        let c = s.load().unwrap();
        let mut input = Input::new(Kind::Image);
        input.text = "first prompt".into();
        let plan = preview(&s, &c, &input).unwrap();
        let ticket: Uuid = serde_json::from_value(plan["ticket"].clone()).unwrap();
        assert!(ticket_matches(&s, &c, &input, ticket).is_ok());
        input.text = "different prompt".into();
        assert!(ticket_matches(&s, &c, &input, ticket).is_err());
    }
    #[test]
    fn preview_ticket_is_invalid_after_revision_change() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store {
            root: dir.path().into(),
            output: dir.path().into(),
        };
        let c = s.load().unwrap();
        let mut input = Input::new(Kind::Image);
        input.text = "revision test".into();
        let plan = preview(&s, &c, &input).unwrap();
        let ticket: Uuid = serde_json::from_value(plan["ticket"].clone()).unwrap();
        let mut changed = c.clone();
        changed.revision += 1;
        assert!(ticket_matches(&s, &changed, &input, ticket).is_err());
    }
    #[test]
    fn image_check_is_read_only_and_decodes_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store {
            root: dir.path().into(),
            output: dir.path().into(),
        };
        let path = dir.path().join("existing.png");
        let image = image::RgbImage::from_pixel(2, 3, image::Rgb([20, 30, 40]));
        image.save(&path).unwrap();
        let report = image_check(&s, Some(&path)).unwrap();
        assert_eq!(report["width"], 2);
        assert_eq!(report["height"], 3);
        assert_eq!(report["submitted"], false);
        assert_eq!(report["network"], false);
    }
}
