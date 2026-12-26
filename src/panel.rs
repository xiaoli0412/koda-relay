//! Native Windows control panel. It owns no provider HTTP implementation.
//! Every request delegates to the same validated backend used by CLI and MCP.
use crate::{
    config::{Config, Kind, Provider, Store},
    magpie::Gateway,
    task::{self, Input, Job, State},
    web,
};
use anyhow::{Context, Result};
use eframe::egui::{self, Align, Color32, Layout, RichText, TextEdit};
use std::{
    process::Command,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};
use uuid::Uuid;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Channels,
    History,
    Help,
}
#[derive(Clone)]
enum Event {
    Catalog(Kind, Result<Vec<String>, String>),
    Submit(Result<Job, String>),
    Query(Result<Job, String>),
}

struct RelayApp {
    store: Store,
    config: Config,
    page: Page,
    kind: Kind,
    draft: Input,
    preview_ticket: Option<Uuid>,
    models: [Vec<String>; 4],
    history: Vec<Job>,
    current_job: Option<Job>,
    worker: Option<Receiver<Event>>,
    busy: String,
    notice: Option<(bool, String)>,
    dirty: bool,
    allow_after_uncertain: bool,
    scroll_to_top: bool,
}
impl RelayApp {
    fn new(cc: &eframe::CreationContext<'_>, store: Store, config: Config) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(18, 21, 25);
        visuals.window_fill = Color32::from_rgb(23, 27, 32);
        visuals.extreme_bg_color = Color32::from_rgb(12, 15, 19);
        visuals.faint_bg_color = Color32::from_rgb(31, 37, 43);
        visuals.selection.bg_fill = Color32::from_rgb(24, 116, 91);
        cc.egui_ctx.set_visuals(visuals);
        let history = task::history(&store).unwrap_or_default();
        let current_job = history
            .iter()
            .find(|j| matches!(j.state, State::Unknown | State::Pending | State::Sending))
            .cloned();
        let kind = Kind::Image;
        Self {
            store,
            config,
            page: Page::Home,
            kind,
            draft: Input::new(kind),
            preview_ticket: None,
            models: std::array::from_fn(|_| Vec::new()),
            history,
            current_job,
            worker: None,
            busy: String::new(),
            notice: None,
            dirty: false,
            allow_after_uncertain: false,
            scroll_to_top: true,
        }
    }
    fn spawn<F>(&mut self, label: &str, work: F)
    where
        F: FnOnce() -> Event + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        self.busy = label.to_owned();
        self.worker = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
    }
    fn poll_worker(&mut self) {
        let received = self.worker.as_ref().map(Receiver::try_recv);
        match received {
            Some(Ok(event)) => {
                self.worker = None;
                self.busy.clear();
                match event {
                    Event::Catalog(kind, result) => match result {
                        Ok(models) => {
                            let count = models.len();
                            self.models[kind.index()] = models;
                            self.notice = Some((
                                true,
                                format!("已读取 {count} 个模型。读取列表不创建生成任务。"),
                            ));
                        }
                        Err(e) => self.notice = Some((false, e)),
                    },
                    Event::Submit(result) | Event::Query(result) => match result {
                        Ok(job) => {
                            self.current_job = if job.state == State::Saved {
                                None
                            } else {
                                Some(job.clone())
                            };
                            self.notice = Some((
                                job.state == State::Saved,
                                format!("{} · {}", job.state.label(), job.detail),
                            ));
                            self.history = task::history(&self.store).unwrap_or_default();
                            self.allow_after_uncertain = false;
                        }
                        Err(e) => self.notice = Some((false, e)),
                    },
                }
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.worker = None;
                self.busy.clear();
                self.notice = Some((
                    false,
                    "后台操作提前结束。请查看任务历史和服务商记录，再决定下一步。".into(),
                ));
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }
    }
    fn fetch_catalog(&mut self, kind: Kind) {
        let config = self.config.clone();
        self.spawn("正在进行只读连接检查…", move || {
            let result = (|| -> anyhow::Result<Vec<String>> {
                if config.active(kind) == Provider::Magpie
                    && matches!(kind, Kind::Image | Kind::Video)
                {
                    let catalog = Gateway::connect()?.catalog()?;
                    Ok(if kind == Kind::Image {
                        catalog.images
                    } else {
                        catalog.videos
                    })
                } else {
                    web::catalog(&config, kind)
                }
            })()
            .map_err(|e| e.to_string());
            Event::Catalog(kind, result)
        });
    }
    fn save_config(&mut self) {
        match self.store.save(&mut self.config) {
            Ok(()) => {
                self.dirty = false;
                self.preview_ticket = None;
                self.notice = Some((true, "设置已加密保存到当前 Windows 用户配置。".into()));
            }
            Err(e) => self.notice = Some((false, e.to_string())),
        }
    }
    fn start_preview(&mut self) {
        self.draft.kind = self.kind;
        match task::preview(&self.store, &self.config, &self.draft) {
            Ok(plan) => {
                self.preview_ticket = plan["ticket"].as_str().and_then(|v| v.parse().ok());
                self.notice = Some((
                    true,
                    format!(
                        "预览就绪，有效 15 分钟。{} · {} · {}",
                        self.config.active(self.kind).label(),
                        plan["model"].as_str().unwrap_or_default(),
                        plan["spec"].as_str().unwrap_or_default()
                    ),
                ));
            }
            Err(e) => {
                self.preview_ticket = None;
                self.notice = Some((false, e.to_string()));
            }
        }
    }
    fn start_submit(&mut self) {
        let Some(ticket) = self.preview_ticket else {
            self.notice = Some((false, "请先运行不收费的参数预览。".into()));
            return;
        };
        if let Err(e) = task::ticket_matches(&self.store, &self.config, &self.draft, ticket) {
            self.preview_ticket = None;
            self.notice = Some((false, format!("预览已失效，未提交。{e}")));
            return;
        }
        if !confirm_submission(&self.config, &self.draft) {
            self.notice = Some((true, "已取消，本次没有提交。".into()));
            return;
        }
        let store = self.store.clone();
        let config = self.config.clone();
        let draft = self.draft.clone();
        self.preview_ticket = None;
        self.allow_after_uncertain = false;
        self.spawn("正在提交并等待服务商回执…", move || {
            Event::Submit(task::submit(&store, &config, &draft, ticket).map_err(|e| e.to_string()))
        });
    }
    fn query_current(&mut self) {
        let Some(job) = self.current_job.clone() else {
            return;
        };
        let store = self.store.clone();
        let config = self.config.clone();
        self.spawn("正在核对同一任务…", move || {
            Event::Query(task::query(&store, &config, job.ticket).map_err(|e| e.to_string()))
        });
    }
    fn topbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading(RichText::new("Koda Relay").strong().size(24.0));
            ui.add_space(8.0);
            ui.label(RichText::new("Rust 本机媒体路由").color(Color32::from_rgb(144, 159, 170)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let mode = if self.config.official {
                    "Koda 官方模式"
                } else {
                    "个人渠道模式"
                };
                ui.label(RichText::new(mode).color(if self.config.official {
                    Color32::LIGHT_BLUE
                } else {
                    Color32::from_rgb(89, 219, 161)
                }));
                if !self.busy.is_empty() {
                    ui.spinner();
                    ui.label(&self.busy);
                } else if self.dirty {
                    ui.label(RichText::new("设置未保存").color(Color32::YELLOW));
                }
            });
        });
        ui.add_space(6.0);
        ui.separator();
    }
    fn home(&mut self, ui: &mut egui::Ui) {
        ui.heading("工作台");
        ui.label(
            RichText::new("用个人渠道制作素材，保留 Koda 的项目与剪辑流程。提交前会再次弹出确认。")
                .color(Color32::from_rgb(164, 175, 184)),
        );
        ui.add_space(12.0);
        if self.config.official {
            callout(
                ui,
                false,
                "当前选择 Koda 官方模式。Relay 不会调用 Koda 私有接口，请在 Koda 原生界面使用官方生成功能。",
            );
        } else if let Some(job) = &self.current_job {
            let text = format!(
                "上一任务 {}，{}，{}。先核对原服务商记录，避免重复下单。",
                job.ticket,
                job.state.label(),
                job.detail
            );
            callout(ui, false, &text);
        }
        if let Some((good, message)) = &self.notice {
            callout(ui, *good, message);
            ui.add_space(8.0);
        }
        ui.horizontal_wrapped(|ui| {
            for kind in Kind::ALL {
                let provider = self.config.active(kind);
                let model = if self.config.lane(kind).model.is_empty() {
                    "未配置模型"
                } else {
                    &self.config.lane(kind).model
                };
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_min_width(195.0);
                    ui.label(RichText::new(kind.label()).strong());
                    ui.label(provider.label());
                    ui.label(
                        RichText::new(model)
                            .small()
                            .color(Color32::from_rgb(147, 160, 171)),
                    );
                });
            }
        });
        ui.add_space(14.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.heading("创建素材");
            ui.horizontal_wrapped(|ui| {
                for kind in Kind::ALL {
                    if ui
                        .selectable_label(self.kind == kind, kind.label())
                        .clicked()
                    {
                        self.kind = kind;
                        self.draft.kind = kind;
                        self.preview_ticket = None;
                    }
                }
            });
            ui.add_space(8.0);
            let can_edit = !self.config.official
                && !matches!(
                    self.config.active(self.kind),
                    Provider::Disabled | Provider::Assistant
                );
            ui.add_enabled_ui(can_edit, |ui| {
                ui.label("提示词或旁白文字");
                let changed = ui
                    .add(
                        TextEdit::multiline(&mut self.draft.text)
                            .desired_rows(5)
                            .desired_width(f32::INFINITY)
                            .hint_text("写下本次任务要生成的内容"),
                    )
                    .changed();
                if changed {
                    self.preview_ticket = None;
                }
                if matches!(self.kind, Kind::Image | Kind::Video | Kind::Describe) {
                    ui.horizontal(|ui| {
                        ui.label("本机参考图");
                        if let Some(path) = &self.draft.image {
                            ui.label(path.display().to_string());
                        } else {
                            ui.label(RichText::new("未选择").weak());
                        }
                        if ui.button("选择图片…").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("图片", &["png", "jpg", "jpeg", "webp"])
                                .pick_file()
                            {
                                self.draft.image = Some(path);
                                self.preview_ticket = None;
                            }
                        }
                        if self.draft.image.is_some() && ui.small_button("移除").clicked() {
                            self.draft.image = None;
                            self.preview_ticket = None;
                        }
                    });
                }
                if self.kind == Kind::Image {
                    ui.horizontal(|ui| {
                        ui.label("尺寸");
                        egui::ComboBox::from_id_salt("draft-image-size")
                            .selected_text(if self.draft.size.is_empty() {
                                "默认"
                            } else {
                                &self.draft.size
                            })
                            .show_ui(ui, |ui| {
                                for (value, label) in [
                                    ("", "默认"),
                                    ("1024x1024", "1024 × 1024"),
                                    ("1536x1024", "1536 × 1024"),
                                    ("1024x1536", "1024 × 1536"),
                                ] {
                                    ui.selectable_value(
                                        &mut self.draft.size,
                                        value.to_owned(),
                                        label,
                                    );
                                }
                            });
                        if self.config.active(self.kind) != Provider::Agnes {
                            ui.label("质量");
                            egui::ComboBox::from_id_salt("draft-quality")
                                .selected_text(if self.draft.quality.is_empty() {
                                    "默认"
                                } else {
                                    &self.draft.quality
                                })
                                .show_ui(ui, |ui| {
                                    for q in ["", "low", "medium", "high", "auto"] {
                                        ui.selectable_value(
                                            &mut self.draft.quality,
                                            q.to_owned(),
                                            if q.is_empty() { "默认" } else { q },
                                        );
                                    }
                                });
                        }
                    });
                } else if self.kind == Kind::Video {
                    ui.horizontal(|ui| {
                        ui.label("时长");
                        ui.add(
                            egui::DragValue::new(&mut self.draft.seconds)
                                .range(4..=12)
                                .suffix(" 秒"),
                        );
                        ui.label("画幅");
                        egui::ComboBox::from_id_salt("draft-video-size")
                            .selected_text(if self.draft.size.is_empty() {
                                "16:9"
                            } else {
                                &self.draft.size
                            })
                            .show_ui(ui, |ui| {
                                for ratio in ["16:9", "9:16", "1:1"] {
                                    ui.selectable_value(
                                        &mut self.draft.size,
                                        ratio.to_owned(),
                                        ratio,
                                    );
                                }
                            });
                    });
                }
            });
            ui.add_space(8.0);
            if self.current_job.is_some() && !self.allow_after_uncertain {
                if ui
                    .checkbox(
                        &mut self.allow_after_uncertain,
                        "我已在原服务商核对上一任务，允许创建新任务",
                    )
                    .changed()
                {
                    self.preview_ticket = None;
                }
            }
            ui.horizontal(|ui| {
                let blocked = self.worker.is_some()
                    || self.config.official
                    || (self.current_job.is_some() && !self.allow_after_uncertain);
                if ui
                    .add_enabled(!blocked, egui::Button::new("预览参数"))
                    .clicked()
                {
                    self.start_preview();
                }
                if self.preview_ticket.is_some() {
                    ui.label(
                        RichText::new("预览不会调用模型").color(Color32::from_rgb(92, 211, 158)),
                    );
                    if ui
                        .add_enabled(!blocked, egui::Button::new("确认并提交本次任务…"))
                        .clicked()
                    {
                        self.start_submit();
                    }
                }
                if self.current_job.is_some()
                    && ui
                        .add_enabled(self.worker.is_none(), egui::Button::new("核对上一任务"))
                        .clicked()
                {
                    self.query_current();
                }
            });
            ui.label(
                RichText::new(format!("输出文件夹：{}", self.config.output.display()))
                    .small()
                    .weak(),
            );
        });
        if let Some(job) = &self.current_job {
            if job.state == State::Saved {
                ui.horizontal(|ui| {
                    ui.label(format!("素材已保存：{}", job.path.display()));
                    if ui.button("在资源管理器中显示").clicked() {
                        let _ = Command::new("explorer.exe")
                            .arg(format!("/select,{}", job.path.display()))
                            .spawn();
                    }
                });
            }
        }
    }
    fn channels(&mut self, ui: &mut egui::Ui) {
        ui.heading("渠道与安全");
        ui.label(
            RichText::new(
                "密钥仅保存在当前 Windows 用户的 DPAPI 加密文件中。模型目录刷新仅发送只读查询。",
            )
            .color(Color32::from_rgb(164, 175, 184)),
        );
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let was_official = self.config.official;
            if ui
                .radio_value(&mut self.config.official, false, "个人渠道")
                .changed()
                || ui
                    .radio_value(&mut self.config.official, true, "Koda 官方")
                    .changed()
            {
                self.dirty = true;
                self.preview_ticket = None;
            }
            if was_official != self.config.official {
                self.allow_after_uncertain = false;
            }
        });
        if self.config.official {
            callout(
                ui,
                false,
                "Relay 不会访问 Koda 私有 API。选择此模式只用于记录偏好，后续生成需在 Koda 原生界面完成并按其费用提示确认。",
            );
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("图片输出目录");
            let response =
                ui.add(TextEdit::singleline(&mut self.config.output).desired_width(450.0));
            if response.changed() {
                self.dirty = true;
                self.preview_ticket = None;
            }
            if ui.button("选择…").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .set_directory(&self.config.output)
                    .pick_folder()
                {
                    self.config.output = path;
                    self.dirty = true;
                    self.preview_ticket = None;
                }
            }
        });
        ui.add_space(8.0);
        for kind in Kind::ALL {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.heading(kind.label());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = if self.models[kind.index()].is_empty() {
                            "检查连接 / 读取模型"
                        } else {
                            "刷新模型目录"
                        };
                        if ui
                            .add_enabled(
                                !self.config.official && self.worker.is_none(),
                                egui::Button::new(label),
                            )
                            .clicked()
                        {
                            self.fetch_catalog(kind);
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label("渠道");
                    let old = self.config.lane(kind).provider;
                    let mut selected = old;
                    egui::ComboBox::from_id_salt(("provider", kind.index()))
                        .selected_text(old.label())
                        .show_ui(ui, |ui| {
                            for provider in kind.providers() {
                                ui.selectable_value(&mut selected, *provider, provider.label());
                            }
                        });
                    if selected != old {
                        self.config.lanes[kind.index()].select(kind, selected);
                        self.dirty = true;
                        self.preview_ticket = None;
                    }
                    ui.label("模型 ID");
                    let model = &mut self.config.lanes[kind.index()].model;
                    if ui
                        .add(
                            TextEdit::singleline(model)
                                .desired_width(280.0)
                                .hint_text("从目录选择或手动填写"),
                        )
                        .changed()
                    {
                        self.dirty = true;
                        self.preview_ticket = None;
                    }
                });
                let provider = self.config.lane(kind).provider;
                if provider == Provider::PureAi {
                    ui.horizontal(|ui| {
                        ui.label("PureAI API 根地址");
                        if ui
                            .add(
                                TextEdit::singleline(&mut self.config.pure_base)
                                    .desired_width(380.0),
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("PureAI 密钥");
                        if ui
                            .add(
                                TextEdit::singleline(&mut self.config.pure)
                                    .password(true)
                                    .desired_width(380.0)
                                    .hint_text("粘贴到本机面板，不要发到聊天"),
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                } else if provider == Provider::Agnes {
                    ui.horizontal(|ui| {
                        ui.label("Agnes API 根地址");
                        if ui
                            .add(
                                TextEdit::singleline(&mut self.config.agnes_base)
                                    .desired_width(380.0),
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Agnes 密钥");
                        if ui
                            .add(
                                TextEdit::singleline(&mut self.config.agnes)
                                    .password(true)
                                    .desired_width(380.0)
                                    .hint_text("粘贴到本机面板，不要发到聊天"),
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                } else if provider == Provider::Compatible {
                    ui.horizontal(|ui| {
                        ui.label("兼容 API 根地址");
                        if ui
                            .add(
                                TextEdit::singleline(&mut self.config.lanes[kind.index()].base)
                                    .desired_width(380.0),
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("兼容接口密钥");
                        if ui
                            .add(
                                TextEdit::singleline(&mut self.config.lanes[kind.index()].key)
                                    .password(true)
                                    .desired_width(380.0)
                                    .hint_text("粘贴到本机面板"),
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                } else if provider == Provider::Magpie {
                    ui.label(
                        RichText::new(if matches!(kind, Kind::Image | Kind::Video) {
                            "通过 Magpie 本机媒体 MCP 查询目录。不会改动 Magpie 配置。"
                        } else {
                            "通过本机回环地址访问已配置的 Magpie 服务。"
                        })
                        .small()
                        .weak(),
                    );
                } else if provider == Provider::Assistant {
                    ui.label(
                        RichText::new("由当前助手处理已授权提供的图片，不会额外调用云端描述接口。")
                            .small()
                            .weak(),
                    );
                } else {
                    ui.label(
                        RichText::new("通道已停用。选择并保存渠道后才能提交。")
                            .small()
                            .weak(),
                    );
                }
                if kind == Kind::Speech {
                    ui.horizontal(|ui| {
                        ui.label("音色 ID");
                        if ui
                            .add(
                                TextEdit::singleline(&mut self.config.lanes[kind.index()].voice)
                                    .desired_width(280.0),
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                }
                if !self.models[kind.index()].is_empty() {
                    ui.horizontal(|ui| {
                        ui.label("目录");
                        egui::ComboBox::from_id_salt(("model-catalog", kind.index()))
                            .selected_text("选择已发现的模型")
                            .show_ui(ui, |ui| {
                                for model in &self.models[kind.index()] {
                                    if ui
                                        .selectable_label(
                                            self.config.lane(kind).model == *model,
                                            model,
                                        )
                                        .clicked()
                                    {
                                        self.config.lanes[kind.index()].model = model.clone();
                                        self.dirty = true;
                                        self.preview_ticket = None;
                                    }
                                }
                            });
                        if !self.models[kind.index()].contains(&self.config.lane(kind).model) {
                            ui.label(
                                RichText::new("当前 ID 不在最近一次目录结果中")
                                    .color(Color32::YELLOW)
                                    .small(),
                            );
                        }
                    });
                }
            });
            ui.add_space(6.0);
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.dirty && self.worker.is_none(),
                    egui::Button::new("保存加密设置"),
                )
                .clicked()
            {
                self.save_config();
            }
            if ui
                .add_enabled(self.dirty, egui::Button::new("放弃未保存更改"))
                .clicked()
            {
                match self.store.load() {
                    Ok(config) => {
                        self.config = config;
                        self.dirty = false;
                        self.preview_ticket = None;
                        self.notice = Some((true, "已重新读取本机设置。".into()));
                    }
                    Err(e) => self.notice = Some((false, e.to_string())),
                }
            }
        });
        if let Some((good, message)) = &self.notice {
            ui.add_space(6.0);
            callout(ui, *good, message);
        }
    }
    fn history_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("本机任务");
            if ui.button("刷新列表").clicked() {
                self.history = task::history(&self.store).unwrap_or_default();
            }
        });
        ui.label(
            RichText::new("不保存提示词、密钥或远端下载链接。未完成任务应核对原服务商记录。")
                .small()
                .weak(),
        );
        ui.add_space(10.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            if self.history.is_empty() {
                ui.label("暂无任务记录。");
            }
            for job in &self.history {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(job.kind.label()).strong());
                        ui.label(job.state.label());
                        ui.label(job.provider.label());
                        ui.label(&job.model);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if job.state == State::Saved {
                                if ui.button("显示文件").clicked() {
                                    let _ = Command::new("explorer.exe")
                                        .arg(format!("/select,{}", job.path.display()))
                                        .spawn();
                                }
                            } else if ui
                                .add_enabled(self.worker.is_none(), egui::Button::new("核对任务"))
                                .clicked()
                            {
                                self.current_job = Some(job.clone());
                                self.query_current();
                            }
                        });
                    });
                    ui.label(format!(
                        "{} · {}",
                        job.created.format("%Y-%m-%d %H:%M:%S"),
                        job.detail
                    ));
                    ui.label(
                        RichText::new(format!("任务号 {}", job.ticket))
                            .small()
                            .weak(),
                    );
                });
            }
        });
        if let Some((good, message)) = &self.notice {
            ui.add_space(8.0);
            callout(ui, *good, message);
        }
    }
    fn help(&mut self, ui: &mut egui::Ui) {
        ui.heading("说明与边界");
        ui.add_space(8.0);
        for (title, body) in [
            (
                "工作方式",
                "Koda Relay 是单独的本机 Rust 桌面程序和 MCP 服务。它不注入 Koda 进程，不修改 Koda 私有 API，也不更改 Magpie 配置。Koda 可通过随包提供的 MCP/Skill 调用已选渠道。",
            ),
            (
                "费用控制",
                "读取模型目录与预览不会调用生成。每笔生成在界面再次确认。请求超时会标记为需核对，不自动重试、不切换到官方渠道。生成费用以服务商实际账单为准。",
            ),
            (
                "图片能力",
                "当前先配置并验证图片通道。PureAI 可直接填写兼容接口，也可通过 Magpie 选择其媒体模型。视频与语音配置项保留，未配置时保持停用。",
            ),
            (
                "数据保护",
                "密钥由 Windows DPAPI 加密后保存在当前用户的 LocalAppData。任务历史不写入提示词或密钥。输出素材仅写到设置的本机文件夹。",
            ),
            (
                "诊断",
                "连接测试使用只读模型目录查询。若服务不支持 /models，可手动填写准确模型 ID。接口地址必须是 HTTPS 公共域名，Magpie 媒体 MCP 走其本机 stdio 连接。",
            ),
        ] {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.heading(title);
                ui.label(body);
            });
            ui.add_space(6.0);
        }
    }
}
impl eframe::App for RelayApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker();
        if self.worker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
        egui::SidePanel::left("relay-navigation")
            .exact_width(206.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(15, 18, 22))
                    .inner_margin(16.0),
            )
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("KODA")
                        .size(12.0)
                        .strong()
                        .color(Color32::from_rgb(92, 211, 158)),
                );
                ui.label(RichText::new("RELAY").size(26.0).strong());
                ui.add_space(20.0);
                for (page, text) in [
                    (Page::Home, "工作台"),
                    (Page::Channels, "渠道设置"),
                    (Page::History, "任务历史"),
                    (Page::Help, "说明"),
                ] {
                    if ui.selectable_label(self.page == page, text).clicked() {
                        self.page = page;
                    }
                    ui.add_space(3.0);
                }
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    ui.separator();
                    ui.label(RichText::new("本机运行 · 无常驻服务").small().weak());
                    ui.label(
                        RichText::new(format!("版本 {}", env!("CARGO_PKG_VERSION")))
                            .small()
                            .weak(),
                    );
                });
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(25, 18)))
            .show(ctx, |ui| {
                self.topbar(ui);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.page {
                        Page::Home => self.home(ui),
                        Page::Channels => self.channels(ui),
                        Page::History => self.history_page(ui),
                        Page::Help => self.help(ui),
                    });
            });
    }
}

fn callout(ui: &mut egui::Ui, good: bool, text: &str) {
    let color = if good {
        Color32::from_rgb(31, 84, 68)
    } else {
        Color32::from_rgb(92, 57, 34)
    };
    egui::Frame::new()
        .fill(color)
        .inner_margin(egui::Margin::symmetric(11, 9))
        .show(ui, |ui| {
            ui.label(text);
        });
}
fn confirm_submission(config: &Config, input: &Input) -> bool {
    let message = format!(
        "本次可能产生服务商费用。只提交这一笔吗？\n\n类型：{}\n渠道：{}\n模型：{}\n参数：{}\n参考图：{}\n输出：{}\n\n提示词不会放入任务历史。取消不会发出请求。",
        input.kind.label(),
        config.active(input.kind).label(),
        config.lane(input.kind).model,
        input.spec(config),
        input
            .image
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "无".into()),
        config.output.display()
    );
    let wide = |text: &str| text.encode_utf16().chain([0u16]).collect::<Vec<_>>();
    let title = wide("Koda Relay · 最终费用确认");
    let body = wide(&message);
    // SAFETY: both buffers remain alive for the synchronous Windows message box.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
        ) == IDYES
    }
}

pub fn launch() -> Result<()> {
    let store = Store::current()?;
    let config = store.load()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1140.0, 800.0])
            .with_min_inner_size([920.0, 660.0])
            .with_title("Koda Relay"),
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
