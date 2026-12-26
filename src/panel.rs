//! Rust 原生桌面。界面只维护草稿和显示状态，网络、凭据、审批与磁盘操作由公共模块处理。
use crate::{
    config::{Config, Kind, Provider, Store},
    magpie::Gateway,
    mcp,
    task::{self, Input, Job, State},
    web,
};
use anyhow::{Context, Result};
use eframe::egui::{self, Align, Color32, FontFamily, Layout, RichText, TextEdit, Vec2};
use std::{
    path::PathBuf,
    process::Command,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};
use uuid::Uuid;

const BG: Color32 = Color32::from_rgb(16, 19, 25);
const CARD: Color32 = Color32::from_rgb(25, 30, 38);
const RIM: Color32 = Color32::from_rgb(49, 56, 68);
const TEXT: Color32 = Color32::from_rgb(235, 240, 245);
const SOFT: Color32 = Color32::from_rgb(166, 179, 195);
const MINT: Color32 = Color32::from_rgb(109, 231, 188);
const WARN: Color32 = Color32::from_rgb(255, 192, 116);
const INK: Color32 = Color32::from_rgb(12, 37, 33);
fn card() -> egui::Frame {
    egui::Frame::new()
        .inner_margin(18)
        .fill(CARD)
        .corner_radius(13)
        .stroke((1., RIM))
}
fn primary(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).color(INK).strong())
        .fill(MINT)
        .min_size(Vec2::new(105., 34.))
}
fn hint(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).size(13.).color(SOFT));
}
fn note(ui: &mut egui::Ui, good: bool, text: &str) {
    let (fg, bg) = if good {
        (MINT, Color32::from_rgb(20, 51, 46))
    } else {
        (WARN, Color32::from_rgb(57, 42, 30))
    };
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(13, 10))
        .fill(bg)
        .corner_radius(9)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.colored_label(fg, text);
        });
}
fn style(ctx: &egui::Context) {
    // 直接读取 Windows 已安装的字体，不安装字体，不随包分发系统字体。
    let fonts_dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "C:\\Windows".into())
        .join("Fonts");
    for name in [
        "msyh.ttc",
        "msyh.ttf",
        "simhei.ttf",
        "simsun.ttc",
        "msjh.ttc",
    ] {
        if let Ok(data) = std::fs::read(fonts_dir.join(name)) {
            let mut f = egui::FontDefinitions::default();
            f.font_data
                .insert("han".into(), egui::FontData::from_owned(data).into());
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                f.families.entry(family).or_default().push("han".into());
            }
            ctx.set_fonts(f);
            break;
        }
    }
    ctx.style_mut(|s| {
        s.visuals = egui::Visuals::dark();
        s.visuals.panel_fill = BG;
        s.visuals.extreme_bg_color = Color32::from_rgb(13, 16, 22);
        s.visuals.window_fill = CARD;
        s.visuals.override_text_color = None;
        s.visuals.widgets.noninteractive.fg_stroke.color = TEXT;
        s.visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(39, 47, 59);
        s.visuals.widgets.inactive.fg_stroke.color = TEXT;
        s.visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(51, 68, 82);
        s.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1., RIM);
        s.visuals.selection.bg_fill = Color32::from_rgb(30, 92, 79);
        s.visuals.selection.stroke.color = MINT;
        s.visuals.hyperlink_color = MINT;
        s.spacing.item_spacing = Vec2::new(10., 10.);
        s.spacing.button_padding = Vec2::new(13., 7.);
        s.spacing.interact_size.y = 32.;
        for (t, sz) in [
            (egui::TextStyle::Body, 15.),
            (egui::TextStyle::Button, 15.),
            (egui::TextStyle::Heading, 20.),
            (egui::TextStyle::Small, 13.),
        ] {
            s.text_styles.insert(t, egui::FontId::proportional(sz));
        }
    });
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Channels,
    History,
    Help,
}
type Outcome<T> = std::result::Result<T, String>;
enum Event {
    Catalog(Kind, Outcome<Vec<String>>),
    Job(Outcome<Job>),
    Image(Outcome<(PathBuf, egui::ColorImage, String)>),
}
struct RelayApp {
    store: Store,
    config: Config,
    original: Config,
    page: Page,
    kind: Kind,
    editing: Kind,
    drafts: [Input; 5],
    preview: Option<(Uuid, String)>,
    catalog: [Vec<String>; 5],
    history: Vec<Job>,
    worker: Option<Receiver<Event>>,
    busy: String,
    notice: Option<(bool, String)>,
    checked_previous: bool,
    thumb: Option<(PathBuf, egui::TextureHandle, String)>,
    confirm_close: bool,
}
impl RelayApp {
    fn new(cc: &eframe::CreationContext<'_>, store: Store, config: Config) -> Self {
        style(&cc.egui_ctx);
        let mut app = Self {
            store,
            original: config.clone(),
            config,
            page: Page::Home,
            kind: Kind::Image,
            editing: Kind::Image,
            drafts: Kind::ALL.map(Input::new),
            preview: None,
            catalog: Default::default(),
            history: vec![],
            worker: None,
            busy: String::new(),
            notice: None,
            checked_previous: false,
            thumb: None,
            confirm_close: false,
        };
        app.refresh_history();
        app
    }
    fn dirty(&self) -> bool {
        self.config != self.original
    }
    fn refresh_history(&mut self) {
        match task::history(&self.store) {
            Ok(v) => self.history = v,
            Err(e) => self.error(e),
        }
    }
    fn unconfirmed(&self) -> Option<&Job> {
        self.history.iter().find(|j| j.state != State::Saved)
    }
    fn error(&mut self, e: impl ToString) {
        self.notice = Some((false, e.to_string()))
    }
    fn ok(&mut self, t: impl Into<String>) {
        self.notice = Some((true, t.into()))
    }
    fn spawn(&mut self, label: &str, f: impl FnOnce() -> Event + Send + 'static) {
        if self.worker.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        self.busy = label.into();
        self.notice = None;
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
    }
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let event = worker.try_recv();
        if matches!(event, Err(TryRecvError::Empty)) {
            ctx.request_repaint_after(Duration::from_millis(90));
            return;
        }
        self.worker = None;
        self.busy.clear();
        match event {
            Ok(Event::Catalog(k, Ok(rows))) => {
                let count = rows.len();
                let found = rows.contains(&self.config.lane(k).model);
                self.catalog[k.index()] = rows;
                if found {
                    self.ok(format!(
                        "已读取 {count} 个模型，目录中有当前模型。未提交生成。"
                    ))
                } else {
                    self.error(format!(
                        "已读取 {count} 个模型，目录中未找到当前 ID。请核对后选择。"
                    ))
                }
            }
            Ok(Event::Image(Ok((path, img, report)))) => {
                self.thumb = Some((
                    path,
                    ctx.load_texture("local-image", img, egui::TextureOptions::LINEAR),
                    report,
                ));
                self.ok("图片完整解码通过。只读取本机文件，没有上传或提交生成。");
            }
            Ok(Event::Job(Ok(job))) => {
                self.refresh_history();
                self.checked_previous = false;
                self.notice = Some((
                    job.state == State::Saved,
                    format!("{} · {}", job.state.label(), job.detail),
                ));
                if job.state == State::Saved && job.kind == Kind::Image {
                    self.inspect(job.path)
                }
            }
            Ok(Event::Catalog(_, Err(e)) | Event::Image(Err(e)) | Event::Job(Err(e))) => {
                self.refresh_history();
                self.error(e)
            }
            Err(_) => {
                self.refresh_history();
                self.error("后台操作中断。先检查任务历史及原渠道订单，不要重复提交。")
            }
        }
    }
    fn inspect(&mut self, path: PathBuf) {
        self.thumb = None;
        let store = self.store.clone();
        self.spawn("正在本机核验图片", move || {
            let read = || -> Result<_> {
                let (v, decoded) = task::read_picture(&store, Some(&path))?;
                let img = decoded.thumbnail(800, 600).to_rgba8();
                let size = [img.width() as usize, img.height() as usize];
                let text = format!(
                    "{} × {}   ·   {}   ·   {:.2} MiB\nSHA-256   {}…",
                    v["width"],
                    v["height"],
                    v["format"].as_str().unwrap_or(""),
                    v["bytes"].as_u64().unwrap_or(0) as f64 / 1048576.,
                    &v["sha256"].as_str().context("缺少指纹")?[..16]
                );
                Ok((
                    path,
                    egui::ColorImage::from_rgba_unmultiplied(size, &img),
                    text,
                ))
            };
            Event::Image(read().map_err(|e| e.to_string()))
        });
    }
    fn fetch(&mut self, k: Kind) {
        if let Err(e) = self.store.ensure_current(&self.config) {
            self.error(e);
            return;
        }
        let config = self.config.clone();
        self.catalog[k.index()].clear();
        self.spawn("正在读取模型目录", move || {
            let read = || -> Result<_> {
                if config.active(k) == Provider::Magpie && matches!(k, Kind::Image | Kind::Video) {
                    let models = Gateway::connect()?.catalog()?;
                    Ok(if k == Kind::Image {
                        models.images
                    } else {
                        models.videos
                    })
                } else {
                    web::catalog(&config, k)
                }
            };
            Event::Catalog(k, read().map_err(|e| e.to_string()))
        })
    }
    fn invalidate(&mut self) {
        self.preview = None;
        self.checked_previous = false;
        self.notice = None;
        self.catalog = Default::default();
    }
    fn save(&mut self) {
        self.invalidate();
        match self.store.save(&mut self.config) {
            Ok(()) => {
                self.original = self.config.clone();
                self.ok("已保存到当前用户的加密配置。新任务使用更新后的渠道。")
            }
            Err(e) => self.error(e),
        }
    }
    fn reload(&mut self) {
        self.invalidate();
        match self.store.load() {
            Ok(cfg) => {
                self.original = cfg.clone();
                self.config = cfg;
                self.ok("已重新加载保存的设置。")
            }
            Err(e) => self.error(e),
        }
    }
    fn preview(&mut self) {
        self.preview = None;
        if self.dirty() {
            self.error("请先保存或撤销设置。");
            return;
        }
        match task::preview(&self.store, &self.config, &self.drafts[self.kind.index()]) {
            Ok(plan) => {
                if let Some(id) = plan["ticket"].as_str().and_then(|s| s.parse().ok()) {
                    self.notice = None;
                    self.preview = Some((
                        id,
                        format!(
                            "{}   /   {}   /   {}",
                            self.config.active(self.kind).label(),
                            self.config.lane(self.kind).model,
                            plan["spec"].as_str().unwrap_or_default()
                        ),
                    ));
                }
            }
            Err(e) => self.error(e),
        }
    }
    fn submit(&mut self) {
        let Some((id, _)) = self.preview.take() else {
            return;
        };
        let draft = self.drafts[self.kind.index()].clone();
        if self.dirty() || self.worker.is_some() {
            return;
        }
        if let Err(e) = task::ticket_matches(&self.store, &self.config, &draft, id) {
            self.error(e);
            return;
        }
        if !mcp::approve(&self.config, &draft) {
            self.ok("已取消，未发送请求。");
            return;
        }
        let (store, cfg) = (self.store.clone(), self.config.clone());
        self.checked_previous = false;
        self.spawn("已确认，正在等候渠道回执", move || {
            Event::Job(task::submit(&store, &cfg, &draft, id).map_err(|e| e.to_string()))
        })
    }
    fn query(&mut self, id: Uuid) {
        let (s, c) = (self.store.clone(), self.config.clone());
        self.spawn("正在查询原任务", move || {
            Event::Job(task::query(&s, &c, id).map_err(|e| e.to_string()))
        })
    }
    fn navigate(&mut self, page: Page) {
        self.page = page;
        self.notice = None;
        if page == Page::History {
            self.refresh_history()
        }
        if page == Page::Channels {
            self.editing = self.kind;
        }
    }
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.);
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(39.), egui::Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 12., MINT);
            for i in [0., 1.] {
                let o = rect.left_top() + egui::vec2(10. + i * 10., 10.);
                painter.line_segment([o, o + egui::vec2(9., 9.5)], (3., INK));
                painter.line_segment(
                    [o + egui::vec2(9., 9.5), o + egui::vec2(0., 19.)],
                    (3., INK),
                );
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.;
                ui.label(RichText::new("Koda Relay").size(19.).strong());
                ui.label(RichText::new("MEDIA   /   02").size(11.).color(MINT));
            });
        });
        ui.add_space(26.);
        hint(ui, "工作空间");
        for (page, name) in [
            (Page::Home, "创作台"),
            (Page::Channels, "渠道设置"),
            (Page::History, "任务记录"),
            (Page::Help, "接入与帮助"),
        ] {
            let active = self.page == page;
            let widget = egui::Button::new(RichText::new(name).size(16.).color(if active {
                MINT
            } else {
                SOFT
            }))
            .fill(if active {
                Color32::from_rgb(23, 55, 51)
            } else {
                Color32::TRANSPARENT
            })
            .corner_radius(9.);
            if ui.add_sized([ui.available_width(), 41.], widget).clicked() {
                self.navigate(page)
            }
        }
        ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
            hint(ui, format!("v{}   /   Windows", env!("CARGO_PKG_VERSION")));
            ui.separator();
            hint(ui, "每笔单独确认\n失败即停，不换渠道");
            ui.label(RichText::new("费用保护已开启").color(MINT));
        });
    }
    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(match self.page {
                    Page::Home => "创作台",
                    Page::Channels => "渠道设置",
                    Page::History => "任务记录",
                    Page::Help => "接入与帮助",
                })
                .size(26.)
                .strong(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can = !self.dirty() && self.worker.is_none();
                if ui
                    .add_enabled(
                        can,
                        egui::Button::new(if self.config.official {
                            "切回个人渠道"
                        } else {
                            "切到 Koda 官方"
                        }),
                    )
                    .on_hover_text("立即保存模式，只影响之后的新任务。")
                    .clicked()
                {
                    self.config.official = !self.config.official;
                    self.save();
                }
                if self.dirty() {
                    ui.colored_label(WARN, "设置未保存");
                } else if self.config.official {
                    ui.colored_label(Color32::LIGHT_BLUE, "Koda 官方");
                } else {
                    ui.colored_label(MINT, "个人渠道");
                }
            });
        });
        if self.worker.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(&self.busy);
            });
        }
        if let Some((good, msg)) = &self.notice {
            note(ui, *good, msg);
        }
        if self.dirty() && self.page != Page::Channels {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(WARN, "设置尚未生效。");
                if ui.button("保存更改").clicked() {
                    self.save()
                }
                if ui.button("撤销更改").clicked() {
                    self.reload()
                }
            });
        }
    }
    fn home(&mut self, ui: &mut egui::Ui) {
        if self.config.official {
            note(
                ui,
                false,
                "Relay 已暂停个人渠道。需要官方生成时，请在 Koda 内查看积分报价并单独批准。",
            );
            self.local_image(ui);
            return;
        }
        if let Some(j) = self.unconfirmed() {
            let id = j.ticket;
            note(
                ui,
                false,
                &format!(
                    "还有未核对的任务   {} · {} · {}",
                    j.kind.label(),
                    j.model,
                    j.state.label()
                ),
            );
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!self.dirty(), egui::Button::new("核对原任务"))
                    .clicked()
                {
                    self.query(id)
                }
                if ui
                    .checkbox(&mut self.checked_previous, "已核对渠道订单，允许另建新任务")
                    .changed()
                {
                    self.preview = None;
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            for k in Kind::ALL {
                if ui.selectable_label(self.kind == k, k.label()).clicked() && self.kind != k {
                    self.kind = k;
                    self.preview = None;
                    self.notice = None;
                }
            }
        });
        let k = self.kind;
        let p = self.config.active(k);
        let ready = self.config.check(k);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(p.label()).size(19.).strong().color(MINT));
                if external(p) {
                    ui.label(RichText::new(self.config.lane(k).model.trim()).size(17.));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("调整渠道").clicked() {
                        self.navigate(Page::Channels)
                    }
                });
            });
            if let Err(e) = ready {
                hint(ui, e.to_string());
                return;
            }
            if p == Provider::Magpie && matches!(k, Kind::Image | Kind::Video) {
                hint(ui, "使用喜鹊现有授权，费用以所选上游为准。");
            } else {
                hint(ui, self.config.endpoint(k));
            }
            ui.separator();
            let draft = &mut self.drafts[k.index()];
            let previous = draft.clone();
            let placeholder = match k {
                Kind::Image => "描述画面主体、环境和光线。可选择一张已授权的参考图。",
                Kind::Video => "描述镜头、运动和主体。",
                Kind::Describe => "选择一张本机图片，说明需要分析的内容。",
                Kind::Speech => "输入要朗读的文字。",
                Kind::Music => "描述原创纯音乐的情绪、速度与乐器。",
            };
            ui.add(
                TextEdit::multiline(&mut draft.text)
                    .desired_rows(4)
                    .margin(12.)
                    .desired_width(f32::INFINITY)
                    .hint_text(placeholder),
            );
            ui.horizontal_wrapped(|ui| {
                let allow_pic = matches!(
                    (k, p),
                    (Kind::Image, Provider::Magpie | Provider::Agnes)
                        | (Kind::Video, Provider::Magpie)
                        | (Kind::Describe, _)
                );
                if allow_pic
                    && ui.button("选择参考图").clicked()
                    && let Some(path) = pick_image()
                {
                    draft.image = Some(path);
                }
                if let Some(file) = &draft.image {
                    ui.label(file.file_name().unwrap_or_default().to_string_lossy())
                        .on_hover_text(file.display().to_string());
                    if ui.small_button("移除").clicked() {
                        draft.image = None
                    }
                }
                if k == Kind::Image || k == Kind::Video {
                    let pixel = ["", "1024x1024", "1536x1024", "1024x1536"];
                    let ratio = ["", "16:9", "9:16", "1:1", "4:3", "3:4", "3:2", "2:3"];
                    let mut sizes = if k == Kind::Video || p == Provider::Agnes {
                        ratio.to_vec()
                    } else {
                        pixel.to_vec()
                    };
                    if k == Kind::Image && p == Provider::Magpie {
                        sizes.extend(&ratio[1..]);
                    }
                    choose(ui, "尺寸", &mut draft.size, &sizes);
                    if k == Kind::Image && p != Provider::Agnes {
                        choose(
                            ui,
                            "质量",
                            &mut draft.quality,
                            &["", "low", "medium", "high", "auto"],
                        );
                    }
                    if k == Kind::Video {
                        ui.add(
                            egui::DragValue::new(&mut draft.seconds)
                                .range(4..=12)
                                .suffix(" 秒"),
                        );
                    }
                }
                let max = if k == Kind::Music { 2000 } else { 6000 };
                hint(ui, format!("{} / {max}", draft.text.chars().count()));
            });
            if previous != *draft {
                self.preview = None;
            }
            let disabled = self.dirty()
                || self.worker.is_some()
                || (self.unconfirmed().is_some() && !self.checked_previous);
            if let Some((_, summary)) = &self.preview {
                note(ui, true, &format!("仅预览   ·   有效 15 分钟\n{summary}"));
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!disabled, primary("核对并提交…")).clicked() {
                        self.submit()
                    }
                    if ui.button("取消预览").clicked() {
                        self.preview = None;
                    }
                    hint(ui, "提交可能收费，下一步仍需确认。");
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    let valid = !self.drafts[k.index()].text.trim().is_empty();
                    if ui
                        .add_enabled(!disabled && valid, primary("预览参数"))
                        .clicked()
                    {
                        self.preview()
                    }
                    hint(ui, "在本机核对，不下单、不上传。");
                });
            }
        });
        ui.horizontal_wrapped(|ui| {
            hint(ui, format!("保存到   {}", self.config.output.display()));
            if self.config.output.is_dir() && ui.small_button("打开文件夹").clicked() {
                self.reveal(self.config.output.clone());
            }
        });
        if let Some(recent) = self
            .history
            .iter()
            .find(|j| j.state == State::Saved)
            .cloned()
        {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "最近保存   {}   ·   {}",
                    recent.kind.label(),
                    recent.detail
                ));
                if ui.button("显示文件").clicked() {
                    self.reveal(recent.path)
                }
            });
        }
        if k == Kind::Image {
            self.local_image(ui);
        }
    }
    fn reveal(&mut self, path: PathBuf) {
        if crate::config::local_path(&path).is_err() || !path.exists() {
            self.error("未找到本机文件或目录。");
            return;
        }
        let mut cmd = Command::new("explorer.exe");
        if path.is_file() {
            cmd.arg("/select,");
        }
        if cmd.arg(path).spawn().is_err() {
            self.error("无法打开资源管理器。")
        }
    }
    fn local_image(&mut self, ui: &mut egui::Ui) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("本地验图").size(17.).strong());
                hint(ui, "PNG · JPEG · WebP    仅本机读取");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("打开已有图片").clicked()
                        && let Some(path) = pick_image()
                    {
                        self.inspect(path)
                    }
                });
            });
            if let Some((path, texture, info)) = &self.thumb {
                let path = path.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Image::new(texture)
                            .max_width(230.)
                            .max_height(156.)
                            .maintain_aspect_ratio(true),
                    );
                    ui.vertical(|ui| {
                        ui.label(path.file_name().unwrap_or_default().to_string_lossy());
                        ui.label(info);
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    if ui.button("显示文件").clicked() {
                        self.reveal(path.clone())
                    }
                    if ui.button("复制路径").clicked() {
                        ui.ctx().copy_text(path.display().to_string());
                    }
                    if ui.button("关闭预览").clicked() {
                        self.thumb = None;
                    }
                });
            }
        });
    }
    fn channels(&mut self, ui: &mut egui::Ui) {
        if self.config.official {
            note(
                ui,
                false,
                "已切到 Koda 官方。切回个人渠道后才能使用以下配置。",
            );
        }
        ui.horizontal_wrapped(|ui| {
            for k in Kind::ALL {
                ui.selectable_value(&mut self.editing, k, k.label());
            }
        });
        let k = self.editing;
        let idx = k.index();
        let changed_before = self.config.clone();
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.heading(k.label());
                let l = &mut self.config.lanes[idx];
                let mut p = l.provider;
                egui::ComboBox::from_id_salt(("provider", idx))
                    .width(155.)
                    .selected_text(p.label())
                    .show_ui(ui, |ui| {
                        for &v in k.providers() {
                            ui.selectable_value(&mut p, v, v.label());
                        }
                    });
                if l.provider != p {
                    l.select(k, p);
                    // 切换服务时清空旧服务的规格与上传选择。只保留用户输入的文字。
                    let text = std::mem::take(&mut self.drafts[idx].text);
                    self.drafts[idx] = Input::new(k);
                    self.drafts[idx].text = text;
                }
                if matches!(k, Kind::Video | Kind::Speech | Kind::Music) {
                    ui.colored_label(WARN, "待配置验证");
                }
            });
            let p = self.config.lane(k).provider;
            let label = match p {
                Provider::Magpie if matches!(k, Kind::Image | Kind::Video) => {
                    "经本机 Magpie 媒体 MCP 路由。可读取实时目录，无需额外填写密钥。"
                }
                Provider::Magpie => "访问本机喜鹊的兼容接口，须确认该端口和能力已经开放。",
                Provider::Official => "此类素材交给 Koda 原生工具，按官方提示审批费用。",
                Provider::Disabled => "已停用。其他通道仍可单独使用。",
                Provider::Assistant => "由当前助手阅读已授权的画面。助手本身可能计费。",
                Provider::Compatible if k == Kind::Music => {
                    "仅适配 MiniMax music_generation 的纯音乐协议。请填写已获权限的服务地址与模型。"
                }
                Provider::Compatible => {
                    "填写 OpenAI 兼容的根地址，通常以 /v1 结尾。不要填具体操作路径。"
                }
                Provider::PureAi => "直连 PureAI，使用独立密钥。通过喜鹊调用请选择 Magpie。",
                Provider::Agnes if k == Kind::Video => {
                    "Agnes 2.5 Flash 仅文生视频。需要本机首帧时请选择 Magpie。"
                }
                Provider::Agnes => "使用 Agnes 接口。图片采用 2K 档，可指定画幅。",
            };
            hint(ui, label);
            if !external(p) {
                return;
            }
            let l = &mut self.config.lanes[idx];
            field(ui, "模型 ID", &mut l.model, false, "填写模型 ID 或读取目录");
            if k == Kind::Speech {
                field(ui, "音色 ID", &mut l.voice, false, "渠道提供的普通音色");
            }
            let pair = match p {
                Provider::PureAi => Some((&mut self.config.pure_base, &mut self.config.pure)),
                Provider::Agnes => Some((&mut self.config.agnes_base, &mut self.config.agnes)),
                Provider::Compatible => Some((&mut l.base, &mut l.key)),
                _ => None,
            };
            if let Some((base, key)) = pair {
                field(ui, "根地址", base, false, "https://…/v1");
                field(ui, "密钥", key, true, "仅在本机填写");
                hint(
                    ui,
                    "更换地址前请先清空旧密钥并保存。密钥不会进入 MCP 消息。",
                );
            } else if p == Provider::Magpie && matches!(k, Kind::Speech | Kind::Describe) {
                ui.horizontal(|ui| {
                    ui.label("本机端口   127.0.0.1");
                    ui.add(egui::DragValue::new(&mut self.config.magpie_port).range(1..=65535));
                });
            }
            if changed_before != self.config {
                self.invalidate();
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !self.dirty() && !self.config.official,
                        egui::Button::new("读取模型目录"),
                    )
                    .on_hover_text("只读查询，使用已保存的地址与授权。")
                    .clicked()
                {
                    self.fetch(k)
                }
                let list = &self.catalog[idx];
                if !list.is_empty() {
                    let selected = &mut self.config.lanes[idx].model;
                    egui::ComboBox::from_id_salt(("catalog", idx))
                        .width(250.)
                        .selected_text(format!("从 {} 个模型中选择", list.len()))
                        .show_ui(ui, |ui| {
                            for v in list {
                                ui.selectable_value(selected, v.clone(), v);
                            }
                        });
                }
                if self.dirty() {
                    hint(ui, "先保存，再读取目录。");
                }
            });
        });
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new("素材输出文件夹").strong());
            let mut path = self.config.output.display().to_string();
            ui.horizontal(|ui| {
                if ui
                    .add(
                        TextEdit::singleline(&mut path)
                            .desired_width((ui.available_width() - 116.).max(180.)),
                    )
                    .changed()
                {
                    self.config.output = PathBuf::from(&path);
                }
                if ui.button("浏览…").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_folder()
                {
                    self.config.output = p;
                }
            });
            hint(ui, "选择本机普通目录。只写入新素材，不覆盖已有文件。");
        });
        if self.config != changed_before {
            self.preview = None;
            self.notice = None;
            self.checked_previous = false;
        }
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(self.dirty(), primary("保存设置")).clicked() {
                self.save()
            }
            if ui
                .button(if self.dirty() {
                    "撤销更改"
                } else {
                    "重新加载"
                })
                .clicked()
            {
                self.reload()
            }
            hint(ui, "当前 Windows 用户  /  DPAPI 加密");
        });
    }
    fn history_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("刷新记录").clicked() {
                self.refresh_history()
            }
            hint(ui, "查询沿用原任务号。记录不包含提示词和密钥。");
        });
        if self.history.is_empty() {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.heading("还没有任务");
                hint(
                    ui,
                    "确认提交后，这里会显示进度、文件路径和回执。仅预览不会创建订单。",
                );
            });
        }
        for i in 0..self.history.len() {
            let j = self.history[i].clone();
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        if j.state == State::Saved { MINT } else { WARN },
                        j.state.label(),
                    );
                    ui.label(format!(
                        "{}    /    {}    /    {}",
                        j.kind.label(),
                        j.provider.label(),
                        j.model
                    ));
                    hint(ui, j.created.format("%Y-%m-%d %H:%M").to_string());
                });
                ui.label(&j.detail);
                hint(ui, format!("{}    ·    {}", j.spec, j.ticket));
                ui.horizontal_wrapped(|ui| {
                    if ui.button("复制任务号").clicked() {
                        ui.ctx().copy_text(j.ticket.to_string());
                    }
                    if j.state == State::Saved {
                        if j.path.is_file() {
                            if ui.button("显示文件").clicked() {
                                self.reveal(j.path.clone())
                            }
                            if ui.button("复制路径").clicked() {
                                ui.ctx().copy_text(j.path.display().to_string())
                            }
                            if j.kind == Kind::Image && ui.button("预览图片").clicked() {
                                self.kind = Kind::Image;
                                self.navigate(Page::Home);
                                self.inspect(j.path.clone());
                            }
                        } else {
                            ui.colored_label(WARN, "文件已移走或不可用");
                        }
                    } else if ui
                        .add_enabled(!self.dirty(), egui::Button::new("查询原任务"))
                        .clicked()
                    {
                        self.query(j.ticket)
                    }
                });
            });
        }
    }
    fn help(&mut self, ui: &mut egui::Ui) {
        card().show(ui,|ui|{
            ui.set_min_width(ui.available_width());
            ui.heading("在 Koda 使用");
            ui.label("通过「自定义」导入随包的 koda-relay 技能，并添加本机命令连接器。已经连接时无需重复安装。");
            if let Ok(exe)=std::env::current_exe(){
                let cli=exe.with_file_name("koda-relay.exe");
                ui.label(egui::RichText::new(cli.display().to_string()).color(MINT));
                ui.horizontal_wrapped(|ui|{
                    if ui.add_enabled(cli.is_file(),egui::Button::new("复制程序路径")).clicked(){ui.ctx().copy_text(cli.display().to_string())}
                    if ui.button("复制参数").clicked(){ui.ctx().copy_text("--mcp".into());}
                    if ui.button("复制检查指令").clicked(){ui.ctx().copy_text("使用 koda-relay，读取渠道并仅预览一张图片的参数。禁止提交、上传和切换到官方。".into());}
                });
                hint(ui,"类型选本机命令，参数单独填 --mcp。Koda 的连接检查应列出随包文档中的工具。");
            }
        });
        for (title, body) in [
            (
                "个人渠道",
                "在渠道设置中选择 Magpie，图片模型填 pureai/gpt-image-2。先读取模型目录，再返回创作台输入提示词并预览。保存的图片可拖入 Koda。",
            ),
            (
                "费用与切换",
                "预览有效 15 分钟。提交前请核对渠道、模型和参考图。个人渠道失败时停止。官方模式只暂停个人渠道，Koda 原生按钮与后台任务仍可能扣积分。",
            ),
            (
                "超时和中断",
                "先核对任务记录及服务商账单。只查询原任务号，不要再次下单。切换模式不会取消已提交的订单。",
            ),
            (
                "隐私",
                "本地加密设置只供当前 Windows 用户使用。任务记录保留时间、模型、规格、状态、编号与路径。已确认的生成会把相应内容发给所选渠道。",
            ),
        ] {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.heading(title);
                hint(ui, body);
            });
        }
    }
}
fn external(p: Provider) -> bool {
    !matches!(
        p,
        Provider::Official | Provider::Assistant | Provider::Disabled
    )
}
fn pick_image() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .add_filter("图片", &["png", "jpg", "jpeg", "webp"])
        .pick_file()
}
fn field(ui: &mut egui::Ui, name: &str, v: &mut String, password: bool, help: &str) {
    ui.push_id(name, |ui| {
        ui.horizontal(|ui| {
            ui.add_sized([78., 30.], egui::Label::new(name));
            ui.add(
                TextEdit::singleline(v)
                    .password(password)
                    .hint_text(help)
                    .desired_width(f32::INFINITY),
            );
        })
    });
}
fn choose(ui: &mut egui::Ui, label: &str, value: &mut String, items: &[&str]) {
    let show = |v: &str| {
        if v.is_empty() {
            "默认".into()
        } else {
            v.to_string()
        }
    };
    egui::ComboBox::from_id_salt(label)
        .selected_text(format!("{label}   {}", show(value)))
        .show_ui(ui, |ui| {
            for &item in items {
                ui.selectable_value(value, item.into(), show(item));
            }
        });
}
impl eframe::App for RelayApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        if ctx.input(|i| i.viewport().close_requested())
            && !self.confirm_close
            && (self.worker.is_some() || self.dirty())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            let msg = if self.worker.is_some() {
                "仍有操作进行中。关闭窗口不会撤销已经提交的订单，之后请先核对原任务。确定关闭？"
            } else {
                "未保存的设置会被放弃。确定关闭？"
            };
            if rfd::MessageDialog::new()
                .set_title("关闭 Koda Relay")
                .set_description(msg)
                .set_buttons(rfd::MessageButtons::YesNo)
                .show()
                == rfd::MessageDialogResult::Yes
            {
                self.confirm_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(182.)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(12, 15, 20))
                    .inner_margin(16),
            )
            .show(ctx, |ui| {
                self.sidebar(ui);
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(24, 19)),
            )
            .show(ctx, |ui| {
                self.header(ui);
                ui.add_space(2.);
                egui::ScrollArea::vertical()
                    .id_salt(self.page as usize)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_enabled_ui(self.worker.is_none(), |ui| match self.page {
                            Page::Home => self.home(ui),
                            Page::Channels => self.channels(ui),
                            Page::History => self.history_page(ui),
                            Page::Help => self.help(ui),
                        });
                    });
            });
    }
}
fn icon() -> egui::IconData {
    let mut rgba = Vec::with_capacity(64 * 64 * 4);
    for y in 0_i32..64 {
        for x in 0_i32..64 {
            let transparent = (x - 32).abs().saturating_sub(19).max(0).pow(2)
                + (y - 32).abs().saturating_sub(19).max(0).pow(2)
                > 13 * 13;
            let triangle = (y - 32).abs() <= 17
                && [27, 45]
                    .iter()
                    .any(|&center| (x - center + (y - 32).abs()).abs() <= 3);
            rgba.extend_from_slice(&if transparent {
                [0; 4]
            } else if triangle {
                INK.to_array()
            } else {
                MINT.to_array()
            });
        }
    }
    egui::IconData {
        rgba,
        width: 64,
        height: 64,
    }
}
pub fn launch() -> Result<()> {
    let store = Store::current()?;
    let config = store.load()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Koda Relay")
            .with_icon(icon())
            .with_inner_size([1080., 740.])
            .with_min_inner_size([830., 540.]),
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "Koda Relay",
        options,
        Box::new(move |cc| Ok(Box::new(RelayApp::new(cc, store, config)))),
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))
    .context("本机面板启动失败")
}

// 仅用于 debug 示例。读取的是内存中的演示配置，不访问用户的历史或密钥。
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod acceptance;
