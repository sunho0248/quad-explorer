//! Slint (default backend: winit + femtovg/OpenGL), 4 panes x 10,000-row ListView.
#![windows_subsystem = "windows"]
use common::*;
use slint::{Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

slint::slint! {
    #[edition = "1.19"]
    import { ListView } from "std-widgets.slint";
    export struct RowData { name: string, size: string, modified: string, sel: bool }
    component Pane inherits Rectangle {
        in property <[RowData]> rows;
        in-out property <length> vy;
        border-width: 1px; border-color: #b0b0b0;
        ListView {
            content-y <=> root.vy;
            for r in rows: Rectangle {
                height: 20px;
                background: r.sel ? #cce5f7 : transparent;
                Text { x: 4px; width: 420px; text: r.name; overflow: elide; vertical-alignment: center; }
                Text { x: 430px; width: 110px; text: r.size; vertical-alignment: center; }
                Text { x: 545px; width: 240px; text: r.modified; vertical-alignment: center; }
            }
        }
    }
    export component Main inherits Window {
        title: "ui-bench slint";
        preferred-width: 1600px; preferred-height: 1000px;
        in property <[RowData]> p0; in property <[RowData]> p1; in property <[RowData]> p2; in property <[RowData]> p3;
        in-out property <length> scroll-y;
        GridLayout {
            Row { Pane { rows: p0; vy <=> root.scroll-y; } Pane { rows: p1; vy <=> root.scroll-y; } }
            Row { Pane { rows: p2; vy <=> root.scroll-y; } Pane { rows: p3; vy <=> root.scroll-y; } }
        }
    }
}

fn model(rows: Vec<Row>) -> ModelRc<RowData> {
    let v: Vec<RowData> = rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| RowData {
            name: SharedString::from(r.name),
            size: r.size.into(),
            modified: r.modified.into(),
            sel: i % 10 == 3,
        })
        .collect();
    ModelRc::new(VecModel::from(v))
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = Main::new()?;
    let mut p = panes().into_iter().map(model);
    ui.set_p0(p.next().unwrap());
    ui.set_p1(p.next().unwrap());
    ui.set_p2(p.next().unwrap());
    ui.set_p3(p.next().unwrap());
    debug_assert_eq!(ui.get_p0().row_count(), ROWS);
    let bench = Rc::new(RefCell::new(Bench::from_args()));
    let weak = ui.as_weak();
    let mut calls = 0u32;
    ui.window()
        .set_rendering_notifier(move |state, _| {
            if let slint::RenderingState::AfterRendering = state {
                // AfterRendering fires before the buffer swap, so frame N-1 is presented
                // when frame N's notification arrives (same rule as the egui spike).
                calls += 1;
                let mut b = bench.borrow_mut();
                if calls > 1 {
                    b.after_frame();
                }
                if calls == 1 || b.animating() {
                    let ui = weak.unwrap();
                    ui.set_scroll_y(-b.scroll_offset());
                    ui.window().request_redraw();
                }
            }
        })
        .expect("femtovg supports rendering notifier");
    ui.run()
}
