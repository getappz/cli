use super::{AppSpec, Desktop, ShellApp, app};
use craft_ui_shell::{
    fonts::{I18nScripts, UiFonts},
    runtime::{InstallSpec, env::SystemReader},
    shell::embed,
};
use eframe::{
    egui::{Context, RawInput, Ui},
    egui_wgpu::WgpuSetup,
    wgpu::MemoryHints,
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

struct Driver {
    desktop: Desktop,
    report: PathBuf,
    after: Option<Instant>,
    done: bool,
}

impl eframe::App for Driver {
    fn raw_input_hook(&mut self, ctx: &Context, _: &mut RawInput) {
        embed::before_input(ctx, |output| {
            self.desktop.output(output);
            self.desktop.frame_input()
        });
    }

    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.desktop.logic(ctx);
        let now = Instant::now();
        if let Some(due) = self.desktop.tick(now) {
            ctx.request_repaint_after(due.saturating_duration_since(now));
        }
        embed::logic(ctx, || self.desktop.close_requested());
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        embed::before_ui(ui.ctx(), frame);
        self.desktop.ui(ui);
        if self.done || !self.desktop.files.open || self.desktop.browser.selected().is_none() {
            return;
        }
        let after = *self
            .after
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(7));
        if let Some(remaining) = after.checked_duration_since(Instant::now()) {
            ui.ctx().request_repaint_after(remaining);
            return;
        }
        let Some(state) = frame.wgpu_render_state() else {
            return;
        };
        let font_atlas = ui.ctx().fonts(|fonts| fonts.font_image_size());
        let adapter = state.adapter.get_info();
        let allocation = state.device.generate_allocator_report().map(|r| {
            json!({
                "allocated_bytes": r.total_allocated_bytes,
                "reserved_bytes": r.total_reserved_bytes,
                "blocks": r.blocks.iter().map(|b| b.size).collect::<Vec<_>>(),
                "allocations": r.allocations.iter().map(|a| (&a.name, a.size)).collect::<Vec<_>>(),
            })
        });
        let data = json!({
            "adapter": adapter.name,
            "backend": format!("{:?}", adapter.backend),
            "target_format": format!("{:?}", state.target_format),
            "font_atlas": font_atlas,
            "allocator": allocation,
        });
        std::fs::write(&self.report, data.to_string()).expect("write isolated GPU report");
        self.done = true;
    }
}

pub(super) fn run(spec: AppSpec) -> eframe::Result {
    let mut options = app::native_options(&spec);
    let memory = std::env::var_os("T3_GPU_PROBE_HINT").is_some_and(|value| value == "memory");
    let report =
        PathBuf::from(std::env::var_os("T3_GPU_PROBE_REPORT").expect("report file is required"));
    let WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup else {
        unreachable!("stock shell creates a wgpu device");
    };
    let original = Arc::clone(&setup.device_descriptor);
    setup.device_descriptor = Arc::new(move |adapter| {
        let mut descriptor = original(adapter);
        if memory {
            descriptor.memory_hints = MemoryHints::MemoryUsage;
        }
        descriptor
    });
    let title = spec.app_id.clone();
    eframe::run_native(
        &title,
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let system = SystemReader::start(move || ctx.request_repaint());
            let install = InstallSpec::new(spec.shell_info, spec.window_system)
                .placement(spec.placement)
                .system(system)
                .app_id(spec.app_id);
            assert!(spec.frame.is_none() && !spec.stories && !spec.windowless_root);
            embed::install(&cc.egui_ctx, install, &UiFonts::new(&I18nScripts))
                .map_err(|error| format!("the runtime could not be installed: {error}"))?;
            Ok(Box::new(Driver {
                desktop: Desktop::new(&cc.egui_ctx),
                report,
                after: None,
                done: false,
            }))
        }),
    )
}
