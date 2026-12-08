//! egui/eframe, 4 panes x 10,000 rows via ScrollArea::show_rows.
//! Build with `--features glow` or `--features wgpu`.
#![windows_subsystem = "windows"]
use common::*;
use eframe::egui;

struct App {
    panes: Vec<Vec<Row>>,
    bench: Bench,
    calls: u32,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // ui() for frame N runs after frame N-1 was presented (vsync), so report then.
        self.calls += 1;
        if self.calls > 1 {
            self.bench.after_frame();
        }
        if self.calls == 1 || self.bench.animating() {
            ui.ctx().request_repaint();
        }
        let full = ui.max_rect();
        let (pw, ph) = (full.width() / 2.0, full.height() / 2.0);
        let off = self.bench.scroll_offset();
        for (p, rows) in self.panes.iter().enumerate() {
            let min = full.min + egui::vec2((p % 2) as f32 * pw, (p / 2) as f32 * ph);
            let rect = egui::Rect::from_min_size(min, egui::vec2(pw - 1.0, ph - 1.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect).id_salt(p), |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
                let mut area = egui::ScrollArea::vertical().id_salt(p).auto_shrink(false);
                if self.bench.animating() {
                    area = area.vertical_scroll_offset(off);
                }
                area.show_rows(ui, ROW_H, rows.len(), |ui, range| {
                    for (i, r) in rows[range.clone()].iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.set_height(ROW_H);
                            if (range.start + i) % 10 == 3 {
                                ui.painter().rect_filled(
                                    ui.max_rect(),
                                    0.0,
                                    egui::Color32::from_rgb(0x30, 0x50, 0x70),
                                );
                            }
                            ui.add_sized([420.0, ROW_H], egui::Label::new(&r.name).truncate());
                            ui.add_sized([110.0, ROW_H], egui::Label::new(&r.size));
                            ui.add_sized([240.0, ROW_H], egui::Label::new(&r.modified));
                        });
                    }
                });
            });
        }
    }
}

fn main() -> eframe::Result {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([WIDTH as f32, HEIGHT as f32])
            .with_title("ui-bench egui"),
        ..Default::default()
    };
    eframe::run_native(
        "ui-bench-egui",
        opts,
        Box::new(|_| {
            Ok(Box::new(App {
                panes: panes(),
                bench: Bench::from_args(),
                calls: 0,
            }))
        }),
    )
}
