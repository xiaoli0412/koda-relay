//! Per-user state. Settings (including API keys) never live inside a project,
//! the plugin, a command line, or an MCP response.
use anyhow::{Context, Result, bail, ensure};
use directories::{BaseDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};
use zeroize::{Zeroize, Zeroizing};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Image,
    Video,
    Speech,
    Describe,
}
impl Kind {
    pub const ALL: [Self; 4] = [Self::Image, Self::Video, Self::Speech, Self::Describe];
    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "图片",
            Self::Video => "视频",
            Self::Speech => "配音",
            Self::Describe => "画面描述",
        }
    }
    pub fn index(self) -> usize {
        self as usize
    }
    pub fn providers(self) -> &'static [Provider] {
        use Provider::*;
        match self {
            Self::Image => &[Magpie, PureAi, Agnes, Compatible, Official, Disabled],
            Self::Video => &[Magpie, Agnes, Official, Disabled],
            Self::Speech => &[Compatible, Magpie, Official, Disabled],
            Self::Describe => &[
                Assistant, Magpie, PureAi, Agnes, Compatible, Official, Disabled,
            ],
        }
    }
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Magpie,
    PureAi,
    Agnes,
    Compatible,
    Assistant,
    Official,
    Disabled,
}
impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Self::Magpie => "Magpie",
            Self::PureAi => "PureAI",
            Self::Agnes => "Agnes",
            Self::Compatible => "兼容接口",
            Self::Assistant => "当前助手",
            Self::Official => "Koda 官方",
            Self::Disabled => "停用",
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Lane {
    pub provider: Provider,
    pub model: String,
    pub voice: String,
    pub base: String,
    pub key: String,
    // Changing providers restores that service's model; never repurpose its key.
    #[serde(default)]
    pub choices: std::collections::BTreeMap<String, String>,
}
impl Drop for Lane {
    fn drop(&mut self) {
        self.key.zeroize()
    }
}
impl Lane {
    pub fn new(k: Kind, p: Provider) -> Self {
        Self {
            provider: p,
            model: default_model(k, p).into(),
            voice: String::new(),
            base: String::new(),
            key: String::new(),
            choices: Default::default(),
        }
    }
    pub fn select(&mut self, k: Kind, p: Provider) {
        if self.provider == p {
            return;
        }
        self.choices
            .insert(self.provider.label().into(), self.model.clone());
        self.provider = p;
        self.model = self
            .choices
            .get(p.label())
            .cloned()
            .unwrap_or_else(|| default_model(k, p).into());
    }
}
pub fn default_model(k: Kind, p: Provider) -> &'static str {
    match (k, p) {
        (Kind::Image, Provider::Magpie) => "pureai/gpt-image-2",
        (Kind::Image, Provider::PureAi) => "gpt-image-2",
        (Kind::Image, Provider::Agnes) => "agnes-image-2.5-flash",
        (Kind::Video, Provider::Agnes) => "agnes-video-2.5-flash",
        (Kind::Video, Provider::Magpie) => "minimax-code/MiniMax-H3",
        _ => "",
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    pub schema: u8,
    pub revision: u64,
    pub official: bool,
    pub lanes: [Lane; 4],
    pub output: PathBuf,
    pub pure: String,
    pub agnes: String,
    /// OpenAI-compatible API roots can be edited in the panel.
    /// Defaults preserve the original project values for existing installations.
    #[serde(default = "default_pure_base")]
    pub pure_base: String,
    #[serde(default = "default_agnes_base")]
    pub agnes_base: String,
    pub magpie_port: u16,
}
fn default_pure_base() -> String {
    "https://pureai.ink/v1".into()
}
fn default_agnes_base() -> String {
    "https://apihub.agnes-ai.com/v1".into()
}
impl Drop for Config {
    fn drop(&mut self) {
        self.pure.zeroize();
        self.agnes.zeroize()
    }
}
impl Config {
    pub fn defaults(output: PathBuf) -> Self {
        use Provider::*;
        // No audio/video inference until the user explicitly configures these lanes.
        Self {
            schema: 1,
            revision: 0,
            official: false,
            output,
            pure: String::new(),
            agnes: String::new(),
            pure_base: default_pure_base(),
            agnes_base: default_agnes_base(),
            magpie_port: 3425,
            lanes: [
                Lane::new(Kind::Image, Magpie),
                Lane::new(Kind::Video, Disabled),
                Lane::new(Kind::Speech, Disabled),
                Lane::new(Kind::Describe, Assistant),
            ],
        }
    }
    pub fn lane(&self, k: Kind) -> &Lane {
        &self.lanes[k.index()]
    }
    pub fn active(&self, k: Kind) -> Provider {
        if self.official {
            Provider::Official
        } else {
            self.lane(k).provider
        }
    }
    pub fn key(&self, k: Kind) -> &str {
        match self.active(k) {
            Provider::PureAi => self.pure.trim(),
            Provider::Agnes => self.agnes.trim(),
            Provider::Compatible => self.lane(k).key.trim(),
            _ => "",
        }
    }
    pub fn endpoint(&self, k: Kind) -> String {
        use Provider::*;
        match self.active(k) {
            Magpie if matches!(k, Kind::Image | Kind::Video) => "Magpie · 本机媒体 MCP".to_owned(),
            Magpie => format!("http://127.0.0.1:{}/v1", self.magpie_port),
            PureAi => self.pure_base.trim().trim_end_matches('/').into(),
            Agnes => self.agnes_base.trim().trim_end_matches('/').into(),
            Compatible => self.lane(k).base.trim().trim_end_matches('/').into(),
            _ => String::new(),
        }
    }
    pub fn check(&self, k: Kind) -> Result<()> {
        let p = self.active(k);
        let lane = self.lane(k);
        ensure!(self.schema == 1, "配置版本不兼容。");
        ensure!(k.providers().contains(&p), "此类型不支持该渠道。");
        match p {
            Provider::Disabled => bail!("{}通道已停用。请先自行配置。", k.label()),
            Provider::Official => {
                bail!("已选择 Koda 官方。请查询原生报价，等用户批准后在 Koda 内执行。")
            }
            Provider::Assistant => bail!("用当前助手查看用户明确提供的画面，不另发云端分析请求。"),
            Provider::Compatible => validate_base(&lane.base)?,
            Provider::Magpie => ensure!(self.magpie_port != 0, "请检查喜鹊端口。"),
            Provider::PureAi | Provider::Agnes => validate_base(&self.endpoint(k))?,
            _ => {}
        }
        ensure!(
            !lane.model.trim().is_empty()
                && lane.model.len() <= 200
                && !lane.model.contains(char::is_control),
            "请核对模型 ID。"
        );
        if k == Kind::Speech {
            ensure!(
                !lane.voice.trim().is_empty() && !lane.voice.contains(char::is_control),
                "请先填写音色 ID。"
            );
        }
        if p != Provider::Magpie {
            ensure!(
                !self.key(k).is_empty(),
                "请在本机面板填写 {} 的密钥。",
                p.label()
            );
        }
        ensure!(
            self.output.is_absolute() && !self.output.to_string_lossy().starts_with(r"\\"),
            "请选择本机的输出文件夹。"
        );
        Ok(())
    }
}
pub fn validate_base(base: &str) -> Result<()> {
    let u = reqwest::Url::parse(base.trim()).context("请填写完整的 HTTPS 接口根地址")?;
    ensure!(
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none()
            && u.host_str().is_some_and(|h| h.contains('.')
                && h.parse::<std::net::IpAddr>().is_err()
                && !h.ends_with(".local")),
        "自定义接口需使用 HTTPS 域名，不含账号、密钥或查询参数。"
    );
    Ok(())
}

#[derive(Clone)]
pub struct Store {
    pub root: PathBuf,
    pub output: PathBuf,
}
impl Store {
    pub fn current() -> Result<Self> {
        let base = BaseDirs::new().context("找不到本机用户目录")?;
        let root = base.data_local_dir().join("KodaRelay");
        let dir = UserDirs::new()
            .and_then(|d| d.video_dir().map(Path::to_owned))
            .unwrap_or_else(|| base.home_dir().join("Videos"));
        Ok(Self {
            root,
            output: dir.join("KodaRelay"),
        })
    }
    fn file(&self) -> PathBuf {
        self.root.join("channels.dpapi")
    }
    pub fn load(&self) -> Result<Config> {
        let path = self.file();
        if !path.try_exists()? {
            return Ok(Config::defaults(self.output.clone()));
        }
        let buf = Zeroizing::new(dpapi(&fs::read(path)?, false)?);
        let cfg: Config = serde_json::from_slice(&buf)
            .map_err(|_| anyhow::anyhow!("配置无法解析，原文件已保留。"))?;
        ensure!(cfg.schema == 1, "配置来自不同版本，已停止写入。");
        Ok(cfg)
    }
    pub fn lock(&self, name: &str) -> Result<fs::File> {
        fs::create_dir_all(&self.root)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(self.root.join(format!("{name}.lock")))?;
        fs2::FileExt::try_lock_exclusive(&file).context("另一个操作尚未完成，请查看原任务。")?;
        Ok(file)
    }
    pub fn save(&self, cfg: &mut Config) -> Result<()> {
        let _guard = self.lock("prefs")?;
        let current = self.load()?;
        ensure!(
            current.revision == cfg.revision,
            "设置已在其他窗口更改，请重新加载。"
        );
        for k in Kind::ALL {
            let (old, new) = (current.lane(k), cfg.lane(k));
            if old.base != new.base && !old.key.is_empty() && new.key == old.key {
                bail!("更换服务地址后请先移除旧密钥，保存后再填写新密钥。")
            }
            if !new.base.trim().is_empty() {
                validate_base(&new.base)?
            }
        }
        validate_base(&cfg.pure_base)?;
        validate_base(&cfg.agnes_base)?;
        let mut next = cfg.clone();
        next.revision += 1;
        let plain = Zeroizing::new(serde_json::to_vec(&next)?);
        atomic(&self.file(), &dpapi(&plain, true)?)?;
        cfg.revision = next.revision;
        Ok(())
    }
}
pub fn atomic(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("无效的本机路径")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).context("无法保存文件")?;
    Ok(())
}
fn dpapi(input: &[u8], protect: bool) -> Result<Vec<u8>> {
    ensure!(
        !input.is_empty() && input.len() < 1024 * 1024,
        "配置大小异常。"
    );
    let src = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut dst = CRYPT_INTEGER_BLOB::default();
    // SAFETY: input is read-only and lives through the synchronous call. On success
    // Windows owns a LocalAlloc buffer; copy, wipe and LocalFree it exactly once.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &src,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut dst,
            )
        } else {
            CryptUnprotectData(
                &src,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut dst,
            )
        };
        ensure!(
            ok != 0 && !dst.pbData.is_null(),
            "无法访问当前 Windows 用户的加密配置。"
        );
        let bytes = std::slice::from_raw_parts_mut(dst.pbData, dst.cbData as usize);
        let data = bytes.to_vec();
        bytes.zeroize();
        LocalFree(dst.pbData.cast());
        Ok(data)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn save_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store {
            root: dir.path().into(),
            output: dir.path().into(),
        };
        let mut cfg = store.load().unwrap();
        let mut stale = cfg.clone();
        cfg.pure = "fake-e2e-value".into();
        store.save(&mut cfg).unwrap();
        assert!(
            !String::from_utf8_lossy(&fs::read(store.file()).unwrap()).contains("fake-e2e-value")
        );
        assert_eq!(store.load().unwrap().pure, cfg.pure);
        assert!(store.save(&mut stale).is_err());
        cfg.official = true;
        store.save(&mut cfg).unwrap();
        assert!(store.load().unwrap().official);
    }
    #[test]
    fn per_provider_selection() {
        let mut lane = Lane::new(Kind::Image, Provider::Magpie);
        lane.model = "custom/one".into();
        lane.select(Kind::Image, Provider::PureAi);
        assert_eq!(lane.model, "gpt-image-2");
        lane.select(Kind::Image, Provider::Magpie);
        assert_eq!(lane.model, "custom/one");
    }
    #[test]
    fn base_restrictions() {
        for url in [
            "http://example.com/v1",
            "https://user:pw@example.com",
            "https://example.test/?token=bad",
            "https://127.0.0.1:77",
        ] {
            assert!(validate_base(url).is_err());
        }
        assert!(validate_base("https://example.org/v1").is_ok())
    }
}
