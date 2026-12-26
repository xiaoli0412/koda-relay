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

// Graphite surfaces with a restrained violet route accent and aqua success state.
const BG: Color32 = Color32::from_rgb(12, 16, 21);
const SIDEBAR: Color32 = Color32::from_rgb(9, 13, 18);
const CARD: Color32 = Color32::from_rgb(18, 24, 31);
const CARD_HI: Color32 = Color32::from_rgb(24, 32, 41);
const RIM: Color32 = Color32::from_rgb(40, 51, 62);
const TEXT: Color32 = Color32::from_rgb(239, 243, 246);
const SOFT: Color32 = Color32::from_rgb(155, 168, 181);
const MINT: Color32 = Color32::from_rgb(116, 224, 204);
const VIOLET: Color32 = Color32::from_rgb(174, 164, 255);
const WARN: Color32 = Color32::from_rgb(245, 190, 112);
const INK: Color32 = Color32::from_rgb(23, 22, 31);
fn card() -> egui::Frame {
    egui::Frame::new()
        .inner_margin(20)
        .fill(CARD)
        .corner_radius(16)
        .stroke((1., RIM))
}
fn primary(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).color(INK).strong())
        .fill(VIOLET)
        .corner_radius(10.)
        .min_size(Vec2::new(132., 40.))
}
fn hint(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).size(13.).color(SOFT));
}
fn note(ui: &mut egui::Ui, good: bool, text: &str) {
    let (fg, bg) = if good {
        (MINT, Color32::from_rgb(17, 43, 41))
    } else {
        (WARN, Color32::from_rgb(48, 37, 27))
    };
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(15, 12))
        .fill(bg)
        .corner_radius(11)
        .stroke((
            1.,
            if good {
                Color32::from_rgb(39, 84, 75)
            } else {
                Color32::from_rgb(91, 66, 39)
            },
        ))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.colored_label(fg, text);
        });
}
fn page_intro(ui: &mut egui::Ui, eyebrow: &str, title: &str, description: &str) {
    ui.add_space(4.);
    ui.label(
        RichText::new(eyebrow)
            .size(11.)
            .strong()
            .monospace()
            .color(VIOLET),
    );
    ui.add_space(4.);
    ui.heading(RichText::new(title).size(29.).strong().color(TEXT));
    ui.add_space(2.);
    hint(ui, description);
    ui.add_space(17.);
}
fn badge(ui: &mut egui::Ui, label: &str, color: Color32) {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(10, 5))
        .fill(Color32::from_rgba_unmultiplied(
            color.r(),
            color.g(),
            color.b(),
            22,
        ))
        .corner_radius(8)
        .stroke((
            1.,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 70),
        ))
        .show(ui, |ui| {
            ui.label(RichText::new(label).size(11.).strong().color(color));
        });
}
fn short_model(value: &str, max: usize) -> String {
    let value = value.trim();
    if max == 0 {
        String::new()
    } else if value.chars().count() <= max {
        value.to_owned()
    } else {
        let mut shortened: String = value.chars().take(max.saturating_sub(1)).collect();
        shortened.push('…');
        shortened
    }
}
fn route_geometry(available_width: f32) -> (f32, f32, f32, f32) {
    let width = available_width.max(520.);
    let gap = if width < 640. {
        8.
    } else if width < 820. {
        10.
    } else {
        13.
    };
    let node_width = ((width - gap * 4.) / 5.).clamp(92., 176.);
    let used = node_width * 5. + gap * 4.;
    let offset = ((width - used) / 2.).max(0.);
    (width, gap, node_width, offset)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteState {
    RelayReady,
    AssistantHandoff,
    OfficialNative,
    Disabled,
    NeedsSetup,
}
fn route_state(provider: Provider, relay_ready: bool) -> RouteState {
    match provider {
        Provider::Assistant => RouteState::AssistantHandoff,
        Provider::Official => RouteState::OfficialNative,
        Provider::Disabled => RouteState::Disabled,
        _ if relay_ready => RouteState::RelayReady,
        _ => RouteState::NeedsSetup,
    }
}
fn route_output(state: RouteState) -> (&'static str, &'static str) {
    match state {
        RouteState::AssistantHandoff => ("当前会话", "由当前助手继续 · Relay 不提交请求"),
        RouteState::RelayReady => ("本机文件", "确认后保存 · 再带入 Koda"),
        RouteState::OfficialNative => ("Koda 内执行", "原生报价 · 用户批准后执行"),
        RouteState::Disabled => ("未执行", "渠道已停用 · 不会提交请求"),
        RouteState::NeedsSetup => ("本机文件", "Relay 渠道待设置"),
    }
}
/// Paints the selected local route. This is a configuration diagram, not a live health probe.
fn route_map(
    ui: &mut egui::Ui,
    nodes: [(&str, &str, &str); 5],
    state: RouteState,
    full_model: &str,
) {
    let (width, gap, node_width, offset) = route_geometry(ui.available_width());
    let height = 112.;
    let (bounds, response) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    let bounds = bounds.translate(egui::vec2(offset, 0.));
    response.on_hover_text(format!("当前选择的完整模型 ID：{full_model}"));
    let painter = ui.painter();
    let node_rects: Vec<_> = (0..5)
        .map(|i| {
            egui::Rect::from_min_size(
                bounds.min + egui::vec2(i as f32 * (node_width + gap), 0.),
                Vec2::new(node_width, height),
            )
        })
        .collect();
    let wire_y = height * 0.52;
    let route_color = match state {
        RouteState::RelayReady => MINT,
        RouteState::AssistantHandoff | RouteState::OfficialNative => VIOLET,
        RouteState::Disabled => SOFT,
        RouteState::NeedsSetup => WARN,
    };
    for pair in node_rects.windows(2) {
        let start = pair[0].left_top() + egui::vec2(node_width, wire_y);
        let end = pair[1].left_top() + egui::vec2(-4., wire_y);
        painter.line_segment([start, end], egui::Stroke::new(1.5, route_color));
        painter.circle_filled(start, 2.5, route_color);
        painter.line_segment(
            [end + egui::vec2(-5., -4.), end],
            egui::Stroke::new(1.5, route_color),
        );
        painter.line_segment(
            [end + egui::vec2(-5., 4.), end],
            egui::Stroke::new(1.5, route_color),
        );
    }
    for (i, (rect, (step, title, detail))) in node_rects.iter().zip(nodes).enumerate() {
        let active = match state {
            RouteState::RelayReady => (1..=3).contains(&i),
            RouteState::AssistantHandoff => i <= 2,
            RouteState::OfficialNative => (1..=3).contains(&i),
            RouteState::Disabled => false,
            RouteState::NeedsSetup => (0..=1).contains(&i),
        };
        painter.rect_filled(*rect, 12., if active { CARD_HI } else { CARD });
        painter.rect_stroke(
            *rect,
            12.,
            egui::Stroke::new(
                1.,
                if active {
                    RIM
                } else {
                    Color32::from_rgb(34, 42, 52)
                },
            ),
            egui::StrokeKind::Inside,
        );
        painter.circle_filled(
            rect.left_top() + egui::vec2(14., 17.),
            3.5,
            if active { route_color } else { SOFT },
        );
        painter.text(
            rect.left_top() + egui::vec2(24., 10.),
            egui::Align2::LEFT_TOP,
            step,
            egui::FontId::monospace(9.),
            SOFT,
        );
        painter.text(
            rect.left_top() + egui::vec2(13., 36.),
            egui::Align2::LEFT_TOP,
            title,
            egui::FontId::proportional(13.),
            if i == 1 { VIOLET } else { TEXT },
        );
        let detail = painter.layout(
            detail.to_owned(),
            egui::FontId::proportional(10.5),
            SOFT,
            (node_width - 26.).max(12.),
        );
        painter.galley(rect.left_top() + egui::vec2(13., 63.), detail, SOFT);
    }
}
fn nav_row(ui: &mut egui::Ui, code: &str, title: &str, active: bool) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 48.), egui::Sense::click());
    let painter = ui.painter();
    if active {
        painter.rect_filled(rect, 11., CARD_HI);
        painter.rect_stroke(
            rect,
            11.,
            egui::Stroke::new(1.0_f32, RIM),
            egui::StrokeKind::Inside,
        );
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min + egui::vec2(0., 11.), Vec2::new(3., 26.)),
            2.,
            VIOLET,
        );
    }
    let code_color = if active { VIOLET } else { SOFT };
    painter.text(
        rect.left_center() + egui::vec2(16., 0.),
        egui::Align2::LEFT_CENTER,
        code,
        egui::FontId::monospace(11.),
        code_color,
    );
    painter.text(
        rect.left_center() + egui::vec2(48., 0.),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(14.),
        if active { TEXT } else { SOFT },
    );
    response.clicked()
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
        s.visuals.extreme_bg_color = Color32::from_rgb(9, 12, 16);
        s.visuals.window_fill = CARD;
        s.visuals.override_text_color = None;
        s.visuals.widgets.noninteractive.fg_stroke.color = TEXT;
        s.visuals.widgets.noninteractive.bg_fill = CARD;
        s.visuals.widgets.inactive.bg_fill = Color32::from_rgb(29, 38, 48);
        s.visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(29, 38, 48);
        s.visuals.widgets.inactive.fg_stroke.color = TEXT;
        s.visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, RIM);
        s.visuals.widgets.hovered.bg_fill = Color32::from_rgb(42, 54, 66);
        s.visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(42, 54, 66);
        s.visuals.widgets.hovered.fg_stroke.color = TEXT;
        s.visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, VIOLET);
        s.visuals.widgets.active.bg_fill = Color32::from_rgb(49, 62, 73);
        s.visuals.widgets.active.fg_stroke.color = TEXT;
        s.visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, VIOLET);
        s.visuals.widgets.open.bg_fill = CARD_HI;
        s.visuals.widgets.open.fg_stroke.color = TEXT;
        s.visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0_f32, RIM);
        s.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, RIM);
        s.visuals.selection.bg_fill = Color32::from_rgb(47, 42, 76);
        s.visuals.selection.stroke.color = VIOLET;
        s.visuals.hyperlink_color = VIOLET;
        s.spacing.item_spacing = Vec2::new(9., 10.);
        s.spacing.button_padding = Vec2::new(14., 9.);
        s.spacing.interact_size.y = 36.;
        for (t, sz) in [
            (egui::TextStyle::Body, 14.),
            (egui::TextStyle::Button, 14.),
            (egui::TextStyle::Heading, 21.),
            (egui::TextStyle::Small, 12.),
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
        ui.add_space(10.);
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(43.), egui::Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 13., VIOLET);
            painter.circle_filled(rect.center(), 13., Color32::from_rgb(34, 31, 28));
            for i in [0., 1.] {
                let o = rect.left_top() + egui::vec2(10. + i * 10., 12.);
                painter.line_segment([o, o + egui::vec2(8., 9.)], (2.5, MINT));
                painter.line_segment(
                    [o + egui::vec2(8., 9.), o + egui::vec2(0., 18.)],
                    (2.5, MINT),
                );
            }
            ui.add_space(3.);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.;
                ui.label(RichText::new("KODA RELAY").size(15.).strong().color(TEXT));
                ui.label(
                    RichText::new("CREATIVE ROUTER")
                        .size(9.)
                        .monospace()
                        .color(SOFT),
                );
            });
        });
        ui.add_space(34.);
        ui.label(
            RichText::new("WORKSPACE")
                .size(10.)
                .strong()
                .monospace()
                .color(SOFT),
        );
        ui.add_space(9.);
        for (page, name) in [
            (Page::Home, "创作台"),
            (Page::Channels, "渠道设置"),
            (Page::History, "任务记录"),
            (Page::Help, "接入与帮助"),
        ] {
            let code = match page {
                Page::Home => "01",
                Page::Channels => "02",
                Page::History => "03",
                Page::Help => "04",
            };
            if nav_row(ui, code, name, self.page == page) {
                self.navigate(page)
            }
            ui.add_space(4.);
        }
        ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
            hint(ui, format!("v{}   ·   WINDOWS", env!("CARGO_PKG_VERSION")));
            ui.add_space(8.);
            egui::Frame::new()
                .fill(CARD)
                .stroke((1., RIM))
                .corner_radius(12)
                .inner_margin(egui::Margin::symmetric(12, 12))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.painter().circle_filled(
                            ui.cursor().left_center() + egui::vec2(5., 1.),
                            4.,
                            MINT,
                        );
                        ui.label(
                            RichText::new("费用保护已开启")
                                .size(12.)
                                .strong()
                                .color(MINT),
                        );
                    });
                    ui.add_space(4.);
                    hint(ui, "每笔单独确认\n失败即停，不换渠道");
                });
            ui.add_space(12.);
            ui.separator();
        });
    }
    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.;
                hint(ui, "KODA RELAY   /   LOCAL MEDIA WORKSPACE");
                ui.label(RichText::new("本地路由 · 云端自选").size(12.).color(TEXT));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can = !self.dirty() && self.worker.is_none();
                let switch = if self.config.official {
                    "切回个人渠道"
                } else {
                    "切到 Koda 官方"
                };
                if ui
                    .add_enabled(can, egui::Button::new(switch).corner_radius(9.))
                    .on_hover_text("立即保存模式，只影响之后的新任务。")
                    .clicked()
                {
                    self.config.official = !self.config.official;
                    self.save();
                }
                if self.dirty() {
                    badge(ui, "设置未保存", WARN);
                } else if self.config.official {
                    badge(ui, "KODA OFFICIAL", Color32::from_rgb(154, 190, 239));
                } else {
                    badge(ui, "PERSONAL ROUTE", MINT);
                }
            });
        });
        if self.worker.is_some() {
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(13, 8))
                .fill(CARD_HI)
                .corner_radius(9)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(&self.busy);
                    });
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
        page_intro(
            ui,
            "KODA RELAY  /  PERSONAL MEDIA",
            "创作台",
            "先看清请求走向，再编辑内容。预览只在本机整理参数。",
        );
        if self.config.official {
            note(
                ui,
                false,
                "Relay 已暂停个人渠道。Koda 内置生成仍由 Koda 自己处理，请在原界面查看积分并单独批准。",
            );
            egui::CollapsingHeader::new("检查已有本机图片")
                .default_open(false)
                .show(ui, |ui| self.local_image(ui));
            return;
        }

        let k = self.kind;
        let p = self.config.active(k);
        let state = route_state(p, self.config.check(k).is_ok());
        let model = self.config.lane(k).model.trim();
        let (model_name, model_detail) = if p == Provider::Magpie {
            if let Some((family, id)) = model.split_once('/') {
                (family.to_owned(), short_model(id, 21))
            } else {
                ("Magpie 模型".to_owned(), short_model(model, 21))
            }
        } else {
            ("当前模型".to_owned(), short_model(model, 21))
        };
        let gateway_name = match state {
            RouteState::AssistantHandoff => "当前助手",
            RouteState::OfficialNative => "Koda 官方",
            RouteState::Disabled => "已停用",
            _ if p == Provider::Magpie => "Magpie",
            _ => p.label(),
        };
        let gateway_detail = match state {
            RouteState::AssistantHandoff => "当前会话 · 不经 Relay",
            RouteState::RelayReady
                if p == Provider::Magpie && matches!(k, Kind::Image | Kind::Video) =>
            {
                "本机 MCP · stdio"
            }
            RouteState::RelayReady => "按当前渠道配置",
            RouteState::NeedsSetup if p == Provider::Disabled => "已停用",
            RouteState::NeedsSetup => "渠道待设置",
        };
        let (output_title, output_detail) = route_output(state);

        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("请求路径").size(16.).strong().color(TEXT));
                    hint(
                        ui,
                        "所选配置路径 · 状态点只表示本地设置完整，不代表在线或账单状态",
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let can_probe = !self.dirty()
                        && self.worker.is_none()
                        && p == Provider::Magpie
                        && matches!(k, Kind::Image | Kind::Video)
                        && ready;
                    if ui
                        .add_enabled(
                            can_probe,
                            egui::Button::new("只读检查模型目录").corner_radius(9.),
                        )
                        .on_hover_text("仅连接 Magpie 媒体 MCP 并读取模型列表，不提交生成。")
                        .clicked()
                    {
                        self.fetch(k);
                    }
                    if ui
                        .add(egui::Button::new("编辑渠道").corner_radius(9.))
                        .clicked()
                    {
                        self.navigate(Page::Channels)
                    }
                });
            });
            ui.add_space(10.);
            let nodes = match state {
                RouteState::AssistantHandoff => [
                    ("01 / INPUT", "用户提供", "明确提供画面"),
                    ("02 / ASSIST", "当前助手", "查看已提供内容"),
                    ("03 / SESSION", "当前会话", "继续现有对话"),
                    ("04 / RELAY", "不参与", "Relay 不读取或代发"),
                    ("05 / OUTPUT", output_title, output_detail),
                ],
                RouteState::OfficialNative => [
                    ("01 / INPUT", "提示词", "交给 Koda 原生"),
                    ("02 / REVIEW", "Koda", "原生流程 · 用户确认"),
                    ("03 / GATEWAY", gateway_name, gateway_detail),
                    ("04 / MODEL", &model_name, &model_detail),
                    ("05 / OUTPUT", output_title, output_detail),
                ],
                RouteState::Disabled => [
                    ("01 / INPUT", "请求", "等待启用的渠道"),
                    ("02 / REVIEW", "Koda Relay", "不会提交请求"),
                    ("03 / GATEWAY", gateway_name, gateway_detail),
                    ("04 / MODEL", &model_name, &model_detail),
                    ("05 / OUTPUT", output_title, output_detail),
                ],
                RouteState::RelayReady | RouteState::NeedsSetup => [
                    ("01 / INPUT", "提示词", "Relay 本机草稿"),
                    ("02 / REVIEW", "Koda Relay", "预览 · 人工确认"),
                    ("03 / GATEWAY", gateway_name, gateway_detail),
                    ("04 / MODEL", &model_name, &model_detail),
                    ("05 / OUTPUT", output_title, output_detail),
                ],
            };
            route_map(ui, nodes, state, model);
            ui.add_space(6.);
            ui.horizontal_wrapped(|ui| {
                if !self.catalog[k.index()].is_empty() {
                    let rows = self.catalog[k.index()].len();
                    let found = self.catalog[k.index()].iter().any(|v| v == model);
                    badge(
                        ui,
                        if found {
                            "模型目录已核对"
                        } else {
                            "目录中未找到所选模型"
                        },
                        if found { MINT } else { WARN },
                    );
                    hint(ui, format!("读到 {rows} 个模型 · 未生成"));
                } else {
                    let message = match state {
                        RouteState::AssistantHandoff => {
                            "当前助手路线已选定。请在当前助手会话中继续，Relay 不读取或修改对话，也不会代发请求。"
                        }
                        RouteState::OfficialNative => {
                            "Koda 官方路线由 Koda 自己执行。先查看原生报价，再由用户明确批准。"
                        }
                        RouteState::Disabled => "此渠道已停用，不会提交或生成请求。",
                        RouteState::NeedsSetup => "此工作区只处理从 Relay 发出的请求，请先完成渠道设置。",
                        RouteState::RelayReady => {
                            "此工作区只处理从 Relay 发出的请求；Koda 内置生成按钮仍由 Koda 自己路由。"
                        }
                    };
                    hint(ui, message);
                }
            });
        });

        match state {
            RouteState::AssistantHandoff => {
                ui.add_space(10.);
                note(
                    ui,
                    true,
                    "已选择当前助手路线。请继续使用现有会话。Relay 不会读取、修改或代发对话，助手平台自身的计费规则仍适用。",
                );
            }
            RouteState::NeedsSetup => {
                ui.add_space(10.);
                note(
                    ui,
                    false,
                    "当前 Relay 路线还未配置完整。先到「渠道」完成设置，当前助手会话不会被读取或改动。",
                );
            }
            RouteState::OfficialNative | RouteState::Disabled | RouteState::RelayReady => {}
        }

        if let Some(j) = self.unconfirmed() {
            let id = j.ticket;
            ui.add_space(10.);
            note(
                ui,
                false,
                &format!(
                    "有一笔尚未核对的任务   {} · {} · {}",
                    j.kind.label(),
                    j.model,
                    j.state.label()
                ),
            );
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!self.dirty(), egui::Button::new("查询原任务"))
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

        ui.add_space(14.);
        ui.horizontal_wrapped(|ui| {
            for (index, kind) in Kind::ALL.into_iter().enumerate() {
                let active = self.kind == kind;
                let label = format!("{:02}  {}", index + 1, kind.label());
                let control = egui::Button::new(RichText::new(label).strong().color(if active {
                    TEXT
                } else {
                    SOFT
                }))
                .fill(if active { CARD_HI } else { BG })
                .stroke((1., if active { VIOLET } else { RIM }))
                .corner_radius(9.)
                .min_size(Vec2::new(112., 37.));
                if ui.add(control).clicked() && !active {
                    self.kind = kind;
                    self.preview = None;
                    self.notice = None;
                }
            }
        });
        let k = self.kind;
        let p = self.config.active(k);
        let ready = self.config.check(k).is_ok();
        ui.add_space(9.);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("请求内容").size(17.).strong().color(TEXT));
                badge(ui, p.label(), if ready { MINT } else { WARN });
                if external(p) {
                    hint(ui, short_model(self.config.lane(k).model.trim(), 38));
                }
            });
            ui.add_space(9.);
            let draft = &mut self.drafts[k.index()];
            let previous = draft.clone();
            let placeholder = match k {
                Kind::Image => "描述主体、场景、构图和光线。可选择一张已授权的参考图。",
                Kind::Video => "描述主体、镜头运动、节奏和画面变化。",
                Kind::Describe => "选择一张本机图片，并说明你希望了解什么。",
                Kind::Speech => "输入要朗读的文字。",
                Kind::Music => "描述原创音乐的情绪、速度、编制与动态。",
            };
            ui.add(
                TextEdit::multiline(&mut draft.text)
                    .desired_rows(4)
                    .margin(egui::Margin::same(13))
                    .desired_width(f32::INFINITY)
                    .hint_text(placeholder),
            );
            ui.add_space(6.);
            ui.horizontal_wrapped(|ui| {
                let allow_pic = matches!(
                    (k, p),
                    (Kind::Image, Provider::Magpie | Provider::Agnes)
                        | (Kind::Video, Provider::Magpie)
                        | (Kind::Describe, _)
                );
                if allow_pic
                    && ui
                        .add(egui::Button::new("＋ 参考图").corner_radius(8.))
                        .clicked()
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
            ui.add_space(8.);
            ui.separator();
            let disabled = !ready
                || self.dirty()
                || self.worker.is_some()
                || (self.unconfirmed().is_some() && !self.checked_previous);
            if let Some((_, summary)) = &self.preview {
                note(ui, true, &format!("预览已就绪 · 15 分钟内有效\n{summary}"));
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!disabled, primary("核对并提交…")).clicked() {
                        self.submit()
                    }
                    if ui.button("取消预览").clicked() {
                        self.preview = None;
                    }
                    hint(ui, "提交可能产生费用，仍需逐项核对并确认。");
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    let valid = !self.drafts[k.index()].text.trim().is_empty();
                    if ui
                        .add_enabled(!disabled && valid, primary("本机预览参数"))
                        .clicked()
                    {
                        self.preview()
                    }
                    hint(ui, "此步只检查请求，不创建上游任务。");
                });
            }
        });

        ui.add_space(10.);
        ui.horizontal_wrapped(|ui| {
            hint(ui, format!("输出目录  ·  {}", self.config.output.display()));
            if self.config.output.is_dir() && ui.small_button("打开输出目录").clicked() {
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
                badge(ui, "最近完成", MINT);
                ui.label(format!("{} · {}", recent.kind.label(), recent.detail));
                if ui.small_button("显示文件").clicked() {
                    self.reveal(recent.path);
                }
            });
        }
        if k == Kind::Image {
            egui::CollapsingHeader::new("检查已有本机图片")
                .default_open(false)
                .show(ui, |ui| self.local_image(ui));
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
                ui.vertical(|ui| {
                    ui.label(RichText::new("本地验图").size(17.).strong());
                    hint(ui, "PNG · JPEG · WebP    仅本机读取");
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(egui::Button::new("选择本机图片").corner_radius(9.))
                        .clicked()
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
                            .max_width(260.)
                            .max_height(180.)
                            .maintain_aspect_ratio(true),
                    );
                    card().show(ui, |ui| {
                        ui.set_min_width(230.);
                        ui.label(RichText::new("文件信息").size(12.).strong().color(VIOLET));
                        ui.add_space(6.);
                        ui.label(
                            RichText::new(path.file_name().unwrap_or_default().to_string_lossy())
                                .strong(),
                        );
                        ui.add_space(3.);
                        hint(ui, info);
                        ui.add_space(10.);
                        badge(ui, "LOCAL ONLY", MINT);
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(egui::Button::new("显示文件").corner_radius(8.))
                        .clicked()
                    {
                        self.reveal(path.clone())
                    }
                    if ui
                        .add(egui::Button::new("复制路径").corner_radius(8.))
                        .clicked()
                    {
                        ui.ctx().copy_text(path.display().to_string());
                    }
                    if ui
                        .add(egui::Button::new("关闭预览").corner_radius(8.))
                        .clicked()
                    {
                        self.thumb = None;
                    }
                });
            } else {
                ui.add_space(10.);
                ui.horizontal(|ui| {
                    badge(ui, "NO UPLOAD", MINT);
                    hint(ui, "打开已有文件只会在本机读取，不会发送给渠道。");
                });
            }
        });
    }
    fn channels(&mut self, ui: &mut egui::Ui) {
        page_intro(
            ui,
            "CONNECTIONS  /  02",
            "渠道设置",
            "管理每类任务的服务路线。密钥只保存在这台 Windows 设备上。",
        );
        if self.config.official {
            note(
                ui,
                false,
                "已切到 Koda 官方。切回个人渠道后才能使用以下配置。",
            );
        }
        ui.horizontal_wrapped(|ui| {
            for (index, k) in Kind::ALL.into_iter().enumerate() {
                let active = self.editing == k;
                let control = egui::Button::new(
                    RichText::new(format!("0{}  {}", index + 1, k.label()))
                        .color(if active { TEXT } else { SOFT })
                        .strong(),
                )
                .fill(if active { CARD_HI } else { BG })
                .stroke((1., if active { VIOLET } else { RIM }))
                .corner_radius(9.)
                .min_size(Vec2::new(116., 38.));
                if ui.add(control).clicked() {
                    self.editing = k;
                }
            }
        });
        ui.add_space(10.);
        let k = self.editing;
        let idx = k.index();
        let changed_before = self.config.clone();
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("ACTIVE MEDIA ROUTE")
                            .size(10.)
                            .strong()
                            .monospace()
                            .color(VIOLET),
                    );
                    ui.heading(k.label());
                });
                ui.add_space(12.);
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
                    badge(ui, "待配置验证", WARN);
                }
            });
            ui.add_space(6.);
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
            egui::Frame::new()
                .fill(CARD_HI)
                .corner_radius(9.)
                .inner_margin(egui::Margin::symmetric(12, 9))
                .show(ui, |ui| hint(ui, label));
            if !external(p) {
                return;
            }
            ui.add_space(8.);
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
                        egui::Button::new("读取模型目录").corner_radius(9.),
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
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("素材输出文件夹").strong());
                    hint(ui, "每份新素材会另存为独立文件，不覆盖现有文件。");
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    badge(ui, "LOCAL STORAGE", MINT);
                });
            });
            ui.add_space(8.);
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
        });
        if self.config != changed_before {
            self.preview = None;
            self.notice = None;
            self.checked_previous = false;
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(self.dirty(), primary("保存渠道设置"))
                .clicked()
            {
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
            hint(ui, "当前 Windows 用户  ·  DPAPI 加密");
        });
    }
    fn history_page(&mut self, ui: &mut egui::Ui) {
        page_intro(
            ui,
            "ACTIVITY  /  03",
            "任务记录",
            "沿用原任务编号查询进度。这里不会显示提示词或渠道密钥。",
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .add(egui::Button::new("刷新记录").corner_radius(9.))
                .clicked()
            {
                self.refresh_history()
            }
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
                    badge(
                        ui,
                        j.state.label(),
                        if j.state == State::Saved { MINT } else { WARN },
                    );
                    ui.label(format!(
                        "{}    /    {}    /    {}",
                        j.kind.label(),
                        j.provider.label(),
                        j.model
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        hint(ui, j.created.format("%Y-%m-%d  %H:%M").to_string());
                    });
                });
                ui.add_space(7.);
                ui.label(&j.detail);
                ui.add_space(3.);
                hint(ui, format!("规格  {}    ·    任务号  {}", j.spec, j.ticket));
                ui.add_space(5.);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(egui::Button::new("复制任务号").corner_radius(8.))
                        .clicked()
                    {
                        ui.ctx().copy_text(j.ticket.to_string());
                    }
                    if j.state == State::Saved {
                        if j.path.is_file() {
                            if ui
                                .add(egui::Button::new("显示文件").corner_radius(8.))
                                .clicked()
                            {
                                self.reveal(j.path.clone())
                            }
                            if ui
                                .add(egui::Button::new("复制路径").corner_radius(8.))
                                .clicked()
                            {
                                ui.ctx().copy_text(j.path.display().to_string())
                            }
                            if j.kind == Kind::Image
                                && ui
                                    .add(egui::Button::new("预览图片").corner_radius(8.))
                                    .clicked()
                            {
                                self.kind = Kind::Image;
                                self.navigate(Page::Home);
                                self.inspect(j.path.clone());
                            }
                        } else {
                            ui.colored_label(WARN, "文件已移走或不可用");
                        }
                    } else if ui
                        .add_enabled(
                            !self.dirty(),
                            egui::Button::new("查询原任务").corner_radius(8.),
                        )
                        .clicked()
                    {
                        self.query(j.ticket)
                    }
                });
            });
        }
    }
    fn help(&mut self, ui: &mut egui::Ui) {
        page_intro(
            ui,
            "DOCUMENTATION  /  04",
            "接入与帮助",
            "把 Koda Relay 接到 Koda 的本机工具入口，并了解费用、隐私与任务恢复方式。",
        );
        card().show(ui,|ui|{
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("连接到 Koda").size(19.).strong());
                    hint(ui, "仅需设置一次本机命令连接器。已连接时请跳过重复导入。");
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| badge(ui, "LOCAL MCP", MINT));
            });
            ui.add_space(9.);
            if let Ok(exe)=std::env::current_exe(){
                let cli=exe.with_file_name("koda-relay.exe");
                egui::Frame::new().fill(CARD_HI).corner_radius(9.).inner_margin(egui::Margin::symmetric(12, 10)).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("COMMAND PATH").size(10.).strong().monospace().color(VIOLET));
                    ui.label(egui::RichText::new(cli.display().to_string()).color(TEXT).monospace());
                });
                ui.add_space(8.);
                ui.horizontal_wrapped(|ui|{
                    if ui.add_enabled(cli.is_file(),egui::Button::new("复制程序路径").corner_radius(8.)).clicked(){ui.ctx().copy_text(cli.display().to_string())}
                    if ui.add(egui::Button::new("复制参数").corner_radius(8.)).clicked(){ui.ctx().copy_text("--mcp".into());}
                    if ui.add(egui::Button::new("复制检查指令").corner_radius(8.)).clicked(){ui.ctx().copy_text("使用 koda-relay，读取渠道并仅预览一张图片的参数。禁止提交、上传和切换到官方。".into());}
                });
                ui.add_space(5.);
                hint(ui,"类型选择本机命令，参数单独填写 --mcp。连接检查应列出随包文档中的工具。");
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
                ui.horizontal(|ui| {
                    ui.label(RichText::new("›").size(20.).strong().color(VIOLET));
                    ui.heading(title);
                });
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
            .exact_width(232.)
            .frame(egui::Frame::new().fill(SIDEBAR).inner_margin(16))
            .show(ctx, |ui| {
                self.sidebar(ui);
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(29, 21)),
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
            .with_title("Koda Relay · Creative Router")
            .with_icon(icon())
            .with_inner_size([1080., 740.])
            .with_min_inner_size([980., 650.]),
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

#[cfg(test)]
mod ui_text_tests {
    use super::{RouteState, route_geometry, route_output, route_state, short_model};
    use crate::config::Provider;

    #[test]
    fn model_label_trims_and_preserves_unicode_boundaries() {
        assert_eq!(short_model("  图像模型  ", 8), "图像模型");
        assert_eq!(short_model("图像模型-高清", 5), "图像模型…");
    }

    #[test]
    fn model_label_respects_zero_and_single_character_limits() {
        assert_eq!(short_model("model", 0), "");
        assert_eq!(short_model("model", 1), "…");
        assert_eq!(short_model("m", 1), "m");
    }

    #[test]
    fn route_nodes_stay_inside_the_diagram_at_common_widths() {
        for available in [0., 520., 600., 639., 640., 720., 819., 820., 932., 1200.] {
            let (width, gap, node_width, offset) = route_geometry(available);
            let used = node_width * 5. + gap * 4.;
            assert!(width >= 520.);
            assert!(node_width >= 92. && node_width <= 176.);
            assert!(offset >= 0.);
            assert!(offset + used <= width + 0.05, "width={width}, used={used}");
        }
    }

    #[test]
    fn assistant_route_is_a_manual_handoff_without_relay_configuration() {
        assert_eq!(
            route_state(Provider::Assistant, false),
            RouteState::AssistantHandoff
        );
        assert_eq!(
            route_output(RouteState::AssistantHandoff),
            ("当前会话", "由当前助手继续 · Relay 不提交请求")
        );
    }

    #[test]
    fn route_states_keep_native_and_disabled_routes_explicit() {
        assert_eq!(route_state(Provider::Magpie, true), RouteState::RelayReady);
        assert_eq!(route_state(Provider::Magpie, false), RouteState::NeedsSetup);
        assert_eq!(
            route_state(Provider::Official, false),
            RouteState::OfficialNative
        );
        assert_eq!(
            route_output(RouteState::OfficialNative),
            ("Koda 内执行", "原生报价 · 用户批准后执行")
        );
        assert_eq!(route_state(Provider::Disabled, false), RouteState::Disabled);
        assert_eq!(
            route_output(RouteState::Disabled),
            ("未执行", "渠道已停用 · 不会提交请求")
        );
    }
}

// 仅用于 debug 示例。读取的是内存中的演示配置，不访问用户的历史或密钥。
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod acceptance;
