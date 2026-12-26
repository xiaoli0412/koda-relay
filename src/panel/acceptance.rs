//! 实际启动 eframe，依次读回四页的渲染结果。关闭输入，永不连接网关。
use super::*;
use eframe::App;
struct Capture {
    app: RelayApp,
    out: PathBuf,
    page: usize,
    frame: u32,
}
const VIEWS: [(Page, &str); 4] = [
    (Page::Home, "home"),
    (Page::Channels, "channels"),
    (Page::History, "history"),
    (Page::Help, "help"),
];
impl App for Capture {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        raw.events
            .retain(|e| matches!(e, egui::Event::Screenshot { .. }));
    }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.page >= VIEWS.len() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.app.page = VIEWS[self.page].0;
        self.app.update(ctx, frame);
        self.frame += 1;
        if self.frame == 4 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        if let Some(img) = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        }) {
            let pixels = img
                .pixels
                .iter()
                .flat_map(|c| c.to_array())
                .collect::<Vec<_>>();
            let dst = self.out.join(format!("{}.png", VIEWS[self.page].1));
            image::save_buffer(
                dst,
                &pixels,
                img.width() as u32,
                img.height() as u32,
                image::ColorType::Rgba8,
            )
            .expect("保存验收图");
            self.page += 1;
            self.frame = 0;
        }
        if self.frame > 180 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close)
        }
        ctx.request_repaint();
    }
}
pub fn run(out: PathBuf) -> Result<()> {
    crate::config::local_path(&out)?;
    std::fs::create_dir(&out)?;
    let tmp = tempfile::tempdir()?;
    let store = Store {
        root: tmp.path().join("data"),
        output: "C:\\Media\\KodaRelay".into(),
    };
    let cfg = Config::defaults(store.output.clone());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Koda Relay · 界面检查")
            .with_inner_size([1080., 740.])
            .with_active(false),
        persist_window: false,
        ..Default::default()
    };
    let dest = out.clone();
    eframe::run_native(
        "Koda Relay UI test",
        options,
        Box::new(move |cc| {
            Ok(Box::new(Capture {
                app: RelayApp::new(cc, store, cfg),
                out: dest,
                page: 0,
                frame: 0,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    for (_, name) in VIEWS {
        anyhow::ensure!(
            out.join(format!("{name}.png")).is_file(),
            "未取得页面 {name}"
        );
    }
    Ok(())
}
