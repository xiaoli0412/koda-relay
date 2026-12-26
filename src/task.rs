//! Paid work has exactly one submission path. A job is reserved before network I/O.
//! A timeout is an unknown outcome, not permission to submit again.
use crate::{
    config::{Config, Kind, Provider, Store, atomic, local_path},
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

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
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
        if self.kind == Kind::Music {
            ensure!(
                self.text.chars().count() <= 2000,
                "纯音乐描述最多 2000 字符。"
            );
        }
        if !matches!(self.kind, Kind::Image | Kind::Video) {
            ensure!(self.size.is_empty(), "该类型无需设置画幅。");
        }
        if self.kind != Kind::Image || p == Provider::Agnes {
            ensure!(self.quality.is_empty(), "该通道不支持此质量参数。");
        }
        if let Some(path) = &self.image {
            ensure!(
                !matches!(self.kind, Kind::Speech | Kind::Music),
                "声音通道只接受文本。"
            );
            ensure!(
                self.kind != Kind::Video || p != Provider::Agnes,
                "Agnes 首帧需要公开 URL。为避免公开上传，请用 Magpie 提交本机首帧。"
            );
            ensure!(
                self.kind != Kind::Image || matches!(p, Provider::Magpie | Provider::Agnes),
                "直连文生图不接受参考图。请切换到喜鹊或 Agnes。"
            );
            local_path(path)?;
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
            match (self.kind, c.active(self.kind)) {
                (Kind::Image, Provider::Agnes) => "1:1",
                (Kind::Image, Provider::PureAi | Provider::Compatible) => "1024x1024",
                (Kind::Video, Provider::Agnes) => "16:9",
                _ => "渠道默认尺寸",
            }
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
            Kind::Music => "1 段原创纯音乐 · MP3 · 时长由模型决定".into(),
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
    let reference_sha256 = input.image.as_deref().map(file_sha256).transpose()?;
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
    local_path(path)?;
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
    s.ensure_current(c)?;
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
    s.ensure_current(c)?;
    let mut plan = input.plan(c)?;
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
    plan["ticket"] = json!(ticket);
    plan["expires"] = json!(expires);
    Ok(plan)
}

/// Check a ticket before showing the final confirmation dialog.
pub fn ticket_matches(s: &Store, c: &Config, input: &Input, ticket: Uuid) -> Result<()> {
    ensure!(
        !job_path(s, ticket).try_exists()?,
        "已登记此任务，请查询原任务。"
    );
    input.validate(c)?;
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
    /// 仅保存服务地址的摘要，防止更换网关后把原任务号发给另一家。
    #[serde(default)]
    route_hash: String,
    pub detail: String,
    #[serde(default)]
    pub bytes: u64,
}
impl Job {
    pub fn public(&self) -> Value {
        let mut data = json!({"state":self.state,"ticket":self.ticket,"kind":self.kind,"provider":self.provider,
            "model":self.model,"detail":self.detail,"bytes":self.bytes,"created":self.created,"spec":self.spec});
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
            Kind::Speech | Kind::Music => "mp3",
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
            route_hash: format!("{:x}", Sha256::digest(c.endpoint(i.kind).as_bytes())),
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
        local_path(&self.path)?;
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
            Kind::Speech | Kind::Music => {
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
            // 同卷硬链接以独占方式创建新名字，不允许覆盖已有文件。
            fs::hard_link(&self.path, &dest)
                .context("无法安全创建正确扩展名的文件，原始文件已保留")?;
            fs::remove_file(&self.path)?;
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
    local_path(path)?;
    let bytes = read_image_bytes(path)?;
    let img = decode_picture(&bytes)?;
    Ok((img.width(), img.height()))
}

fn read_image_bytes(path: &Path) -> Result<Vec<u8>> {
    local_path(path)?;
    ensure!(
        path.is_file() && path.metadata()?.len() <= 256 * 1024 * 1024,
        "请选择不超过 256 MiB 的本机图片。"
    );
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(256 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .context("无法读取图片")?;
    ensure!(bytes.len() <= 256 * 1024 * 1024, "图片超过 256 MiB。");
    Ok(bytes)
}

// 尺寸、完整解码、预览缩略图和文件摘要必须对应同一份字节。
fn decode_picture(bytes: &[u8]) -> Result<image::DynamicImage> {
    let reader = || image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format();
    let mut img = reader()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(384 * 1024 * 1024);
    img.limits(limits.clone());
    let (w, h) = img.into_dimensions().context("图片头无效")?;
    ensure!(
        (w as u64) * (h as u64) <= 48_000_000 && w > 0 && h > 0,
        "图片尺寸异常。"
    );
    let mut reader = reader()?;
    reader.limits(limits);
    reader.decode().context("图片无法完整解码")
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
    Ok(read_picture(s, requested)?.0)
}
pub(crate) fn read_picture(
    s: &Store,
    requested: Option<&Path>,
) -> Result<(Value, image::DynamicImage)> {
    let path = match requested {
        Some(path) => path.to_owned(),
        None => {
            let mut candidates = Vec::new();
            let configured = s.load()?.output.clone();
            local_path(&configured)?;
            if configured.is_dir() {
                for entry in fs::read_dir(&configured)?.flatten() {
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
    local_path(&path)?;
    ensure!(
        path.is_file() && !path.is_symlink(),
        "图片必须是本机普通文件"
    );
    let bytes = read_image_bytes(&path)?;
    let format = image::guess_format(&bytes).context("图片格式无法识别")?;
    ensure!(
        matches!(
            format,
            image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP
        ),
        "仅支持 PNG、JPEG 或 WebP 图片"
    );
    let decoded = decode_picture(&bytes)?;
    let (width, height) = (decoded.width(), decoded.height());
    let digest = Sha256::digest(&bytes);
    Ok((
        json!({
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
        }),
        decoded,
    ))
}
fn accept_mag(j: &mut Job, reply: &Value) -> Result<()> {
    // 在尝试读取文件之前保留首个上游编号。部分写入不能让收据丢失。
    if j.remote.is_none() {
        j.remote = magpie::task_id(reply);
    }
    if j.path.is_file() {
        return j.accept();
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
pub(crate) fn submit(s: &Store, c: &Config, r: &Input, ticket: Uuid) -> Result<Job> {
    let _guard = s.lock("submit")?;
    if job_path(s, ticket).try_exists()? {
        return Job::load(s, ticket);
    }
    let settings_guard = s.lock("prefs")?;
    // 锁住已审核的参考文件，避免确认后到发送前被改写或替换。
    use std::os::windows::fs::OpenOptionsExt;
    let _reference = if let Some(path) = &r.image {
        local_path(path)?;
        Some(
            fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(path)
                .context("参考图正在被修改，请重新预览")?,
        )
    } else {
        None
    };
    let preview = verify_ticket(s, c, r, ticket)?;
    r.validate(c)?;
    fs::create_dir_all(&c.output)?;
    let mut j = Job::reserve(c, r, ticket);
    ensure!(!j.path.try_exists()?, "目标路径已存在。");
    j.record(s)?;
    // The reservation is durable before consumption. A crash after this point
    // can only return the same job, never create a second provider request.
    consume_ticket(s, preview)?;
    drop(settings_guard);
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
    s.ensure_current(c)?;
    c.check(j.kind)?;
    ensure!(
        j.provider == c.active(j.kind)
            && j.model == c.lane(j.kind).model
            && j.route_hash == format!("{:x}", Sha256::digest(c.endpoint(j.kind).as_bytes())),
        "请切回原渠道、地址和模型再查。"
    );
    local_path(&j.path)?;
    ensure!(
        j.path
            .file_stem()
            .and_then(|v| v.to_str())
            .is_some_and(|stem| stem.starts_with("relay-")
                && stem.ends_with(&j.ticket.simple().to_string()[..14])),
        "回执文件名不匹配。"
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
    fn fixture() -> (tempfile::TempDir, Store, Config, Input) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store {
            root: dir.path().join("data"),
            output: dir.path().to_owned(),
        };
        let c = s.load().unwrap();
        let mut i = Input::new(Kind::Image);
        i.text = "机密创意，仅用于验证".into();
        (dir, s, c, i)
    }
    fn new_ticket(s: &Store, c: &Config, i: &Input) -> Uuid {
        let v = preview(s, c, i).unwrap();
        serde_json::from_value(v["ticket"].clone()).unwrap()
    }
    #[test]
    fn expired_and_consumed_tickets_fail_before_io() {
        let (_d, s, c, i) = fixture();
        let id = new_ticket(&s, &c, &i);
        let mut ticket = load_ticket(&s, id).unwrap();
        ticket.expires = Local::now() - ChronoDuration::minutes(1);
        atomic(&ticket_path(&s, id), &serde_json::to_vec(&ticket).unwrap()).unwrap();
        assert!(ticket_matches(&s, &c, &i, id).is_err());
        let other = new_ticket(&s, &c, &i);
        consume_ticket(&s, load_ticket(&s, other).unwrap()).unwrap();
        assert!(ticket_matches(&s, &c, &i, other).is_err());
        assert!(history(&s).unwrap().is_empty());
    }
    #[test]
    fn reference_content_and_size_are_bound() {
        let (d, s, c, mut i) = fixture();
        let p = d.path().join("input.png");
        image::RgbImage::from_pixel(2, 3, image::Rgb([25, 69, 88]))
            .save(&p)
            .unwrap();
        i.image = Some(p.clone());
        let id = new_ticket(&s, &c, &i);
        let raw = fs::read_to_string(ticket_path(&s, id)).unwrap();
        assert!(!raw.contains(&i.text) && !raw.contains("input.png"));
        assert!(ticket_matches(&s, &c, &i, id).is_ok());
        i.size = "1536x1024".into();
        assert!(ticket_matches(&s, &c, &i, id).is_err());
        i.size.clear();
        image::RgbImage::from_pixel(2, 3, image::Rgb([26, 69, 88]))
            .save(&p)
            .unwrap();
        assert!(ticket_matches(&s, &c, &i, id).is_err());
    }
    #[test]
    fn no_unsaved_or_stale_preview() {
        let (_d, s, mut c, i) = fixture();
        let old = c.clone();
        let id = new_ticket(&s, &c, &i);
        c.lanes[0].model = "different/choice".into();
        assert!(preview(&s, &c, &i).is_err());
        s.save(&mut c).unwrap();
        assert!(ticket_matches(&s, &old, &i, id).is_err());
        assert!(preview(&s, &old, &i).is_err());
    }
    #[test]
    fn an_unfinished_request_only_polls_its_original_route() {
        let (_d, s, mut c, i) = fixture();
        let mut job = Job::reserve(&c, &i, Uuid::new_v4());
        accept_mag(
            &mut job,
            &json!({"content":[{"text":"generation_result id: image-test-only"}]}),
        )
        .unwrap();
        assert_eq!(job.state, State::Pending);
        assert_eq!(job.remote.as_deref(), Some("image-test-only"));
        job.record(&s).unwrap();
        c.official = true;
        s.save(&mut c).unwrap();
        assert!(query(&s, &c, job.ticket).is_err());
        assert_eq!(Job::load(&s, job.ticket).unwrap().state, State::Pending);
    }
    #[test]
    fn final_file_recovers_without_network() {
        let (_d, s, c, i) = fixture();
        let job = Job::reserve(&c, &i, Uuid::new_v4());
        job.record(&s).unwrap();
        image::RgbImage::from_pixel(2, 3, image::Rgb([8, 48, 50]))
            .save(&job.path)
            .unwrap();
        let recovered = query(&s, &c, job.ticket).unwrap();
        assert_eq!(recovered.state, State::Saved);
        assert!(recovered.detail.contains("2 × 3"));
        assert_eq!(
            submit(&s, &c, &i, job.ticket).unwrap().bytes,
            recovered.bytes
        );
        assert_eq!(history(&s).unwrap().len(), 1);
    }
    #[test]
    fn lock_is_exclusive_even_across_store_handles() {
        let (_d, s, _c, _i) = fixture();
        let lock = s.lock("submit").unwrap();
        assert!(s.clone().lock("submit").is_err());
        drop(lock);
        assert!(s.lock("submit").is_ok());
    }
    #[test]
    fn only_configured_image_folder_is_inspected() {
        let (d, s, mut c, _i) = fixture();
        c.output = d.path().join("custom");
        fs::create_dir(&c.output).unwrap();
        s.save(&mut c).unwrap();
        let p = c.output.join("art.png");
        image::RgbImage::new(9, 8).save(&p).unwrap();
        assert_eq!(image_check(&s, None).unwrap()["width"], 9);
        let mut truncated = fs::read(&p).unwrap();
        truncated.truncate(35);
        fs::write(&p, truncated).unwrap();
        assert!(image_check(&s, None).is_err());
    }
}
