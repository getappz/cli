use super::*;
use std::time::{Duration, Instant};

// Drives the same controls and RPC session as the interactive client.
pub struct Workload {
    start: Instant,
    stage: u8,
    samples: usize,
    scroll: usize,
    since: Instant,
}
impl Workload {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            start: now,
            since: now,
            stage: 0,
            samples: 0,
            scroll: 0,
        }
    }
    pub fn offset(&self) -> Option<f32> {
        (self.stage == 3).then_some((self.scroll % 80) as f32 * 14.)
    }
    pub fn step(&mut self, app: &mut Desktop, ctx: &egui::Context) {
        if self.start.elapsed() > Duration::from_secs(150) {
            eprintln!("BENCH timed-out {}", app.status);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        match self.stage {
            0 if app.ready => {
                eprintln!("BENCH ready");
                self.stage = 1;
                self.since = Instant::now();
            }
            1 if self.since.elapsed() > Duration::from_secs(12) => {
                eprintln!("BENCH stream");
                self.stage = 2;
                app.send("send", json!("Play the recorded response."));
            }
            2 if app
                .chat
                .iter()
                .any(|line| line.contains("send it again as often as you need.")) =>
            {
                eprintln!("BENCH scroll");
                self.stage = 3;
            }
            3 => {
                self.scroll += 1;
                if self.scroll == 100 {
                    self.stage = 4;
                    app.dock = Arc::new(Workspace::new(Layout::new(
                        Some(Node::tabs(vec![false, true], 1)),
                        vec![],
                    )));
                    app.send("open", json!({"cols":80,"rows":24}));
                }
            }
            4 if app.opened => {
                self.stage = 5;
                app.send("write", json!("echo (6 * 71234)\r"));
            }
            5 if app.screen.screen().contents().contains("427404") => {
                self.stage = 6;
                app.send("close", Value::Null);
            }
            6 if !app.opened => {
                eprintln!("BENCH complete");
                self.stage = 7;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            _ => {}
        }
        if self.stage == 3 {
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if self.stage == 1 {
            ctx.request_repaint_after(Duration::from_secs(12).saturating_sub(self.since.elapsed()));
        } else {
            ctx.request_repaint_after(Duration::from_secs(2));
        }
    }
    pub fn sample(&mut self, t: Instant) {
        if self.stage == 2 || self.stage == 3 {
            self.samples += 1;
            eprintln!("BENCH frame {} {}", self.stage, t.elapsed().as_micros());
        }
    }
}
