//! Opt-in, read-only HH:MM preview for the explicitly assigned square dial pair.
use super::{DocState, Document, FaceIdentity, NodeId, SampleMode, SuggestionScope, WatchfaceSetup, recheck};
use crate::{
    a11y,
    dialogs::WatchfaceWorker,
    i18n::{tr, trf},
};
use figcraft_engine::{
    cmd::file::watchface_resources::{LayerIdentity, render_watchface_frame},
    file_access,
    watchface_preview::{
        bound_digital::resolve_centered_bound_digital_snapshot,
        core::{Mode, Time},
        owner::{Identity, Stamp},
        playback::Speed,
    },
};
use std::sync::{Arc, mpsc};

#[path = "watchface_transport.rs"]
mod transport;
use transport::{Owner, Transport};

struct Rendered {
    mode: Mode,
    text: String,
    pixels: egui::ColorImage,
}

fn render(source: &Arc<Document>, page: NodeId, face: FaceIdentity, mode: Mode, time: Time) -> Option<Rendered> {
    let snapshot = resolve_centered_bound_digital_snapshot(source, page, face.root, face.text, time, mode).ok()?;
    let layer = LayerIdentity { id: snapshot.root.id, guid: snapshot.root.guid };
    let mode = match mode {
        Mode::Active => SampleMode::Active,
        Mode::Aod => SampleMode::Aod,
    };
    let frame = render_watchface_frame(&snapshot.document, page, layer, mode).ok()?;
    // Read the actual clock layer from the exact document that produced these pixels.
    let text = snapshot.document.node(snapshot.text.id)?.kind.text()?.characters.clone();
    let rgba = image::load_from_memory_with_format(&frame.png, image::ImageFormat::Png).ok()?.to_rgba8();
    if rgba.dimensions() != (466, 466) {
        return None;
    }
    let mode = match frame.mode {
        SampleMode::Active => Mode::Active,
        SampleMode::Aod => Mode::Aod,
    };
    Some(Rendered { mode, text, pixels: egui::ColorImage::from_rgba_unmultiplied([466, 466], rgba.as_raw()) })
}

pub(super) struct Player {
    transport: Transport,
    mode: Mode,
    // Keep one in-flight job even across seeks. Dropping the setup drops its private receiver.
    pending: Option<(Stamp, mpsc::Receiver<Option<Rendered>>)>,
    failed: bool,
}

impl Player {
    fn controls(&mut self, ui: &mut egui::Ui) {
        let t = &mut self.transport;
        ui.horizontal(|ui| {
            if t.clock.is_playing() {
                if ui.button(tr("Pause")).clicked() {
                    t.pause();
                }
            } else if ui.button(tr("Play")).clicked() {
                t.clock.play();
            }
            let mut speed = t.clock.speed();
            for (value, label) in [(Speed::RealTime, tr("1×")), (Speed::MinutePerSecond, tr("60×")), (Speed::HourPerSecond, tr("3600×"))] {
                ui.radio_value(&mut speed, value, label);
            }
            t.clock.set_speed(speed);
        });
        let mut seconds = t.clock.millis_of_day() / 1000;
        let name = tr("Seconds since midnight");
        let response = ui.add(egui::Slider::new(&mut seconds, 0..=86_399).text(name));
        a11y::slider(&response, name, Some(f64::from(seconds)), 0., 86_399.);
        if response.changed() {
            t.seek(seconds);
        }
        ui.label(trf("Requested time {time}", &[("time", &t.requested())]));
        let old = self.mode;
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.mode, Mode::Active, tr("Preview ACTIVE"));
            ui.radio_value(&mut self.mode, Mode::Aod, tr("Preview AOD"));
        });
        if self.mode != old {
            t.close();
            self.failed = false;
        }
    }

    fn update(&mut self, ctx: &egui::Context, setup: &WatchfaceSetup, face: FaceIdentity, worker: &mut WatchfaceWorker) {
        let t = &mut self.transport;
        if let Some((stamp, result)) = &self.pending {
            let frame = match result.try_recv() {
                Ok(frame) => frame,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => None,
            };
            if t.gate.accepts(*stamp) {
                if let Some(frame) = frame.filter(|_| figcraft_text::layout_generation() == t.owner.fonts) {
                    t.publish(ctx, *stamp, frame.mode, frame.text, frame.pixels);
                } else {
                    self.failed = true;
                    t.pause();
                }
            }
            self.pending = None;
        }
        // Both supported modes show only hours and minutes. Coalesce ticks while rendering.
        if worker.busy() || self.failed || t.display.as_ref().is_some_and(|(text, _, mode)| *mode == self.mode && text == &t.requested()[..5]) {
            return;
        }
        let identity =
            Identity { uid: setup.uid, revision: setup.source_revision, page_id: setup.page.0, root_id: face.root.id.0, root_guid: face.root.guid.0 };
        let (Ok(stamp), Ok(time)) = (t.gate.request(identity, None), t.clock.time()) else {
            self.failed = true;
            t.pause();
            return;
        };
        let (source, page, mode) = (setup.source.clone(), setup.page, self.mode);
        let viewport = t.owner.viewport;
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let builder = std::thread::Builder::new().name("figcraft-watchface-preview".into()).stack_size(figcraft_render::RENDER_STACK);
        let job = worker.start(builder, move || {
            let frame = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render(&source, page, face, mode, time))).ok().flatten();
            let _ = tx.send(frame);
            wake.request_repaint_of(viewport);
            wake.request_repaint_of(egui::ViewportId::ROOT);
        });
        match job {
            Ok(true) => self.pending = Some((stamp, rx)),
            Ok(false) => t.gate.close(),
            Err(_) => {
                self.failed = true;
                t.pause();
            }
        }
    }
}

pub(super) enum StopNotice {
    New,
    Shown,
}

impl WatchfaceSetup {
    pub(super) fn invalidate_preview(&mut self) {
        if self.preview.take().is_some() {
            self.preview_notice = Some(StopNotice::New);
        }
    }

    pub(in crate::dialogs) fn preview_ui(
        &mut self,
        ui: &mut egui::Ui,
        ds: &DocState,
        scope: Option<SuggestionScope>,
        viewport: egui::ViewportId,
        now: f64,
        worker: &mut WatchfaceWorker,
    ) {
        if ui.ctx().viewport_id() != viewport {
            return;
        }
        self.preview_content(ui, ds, scope, viewport, now, worker);
        // Keep this separate from suggestion notices, even when no restart button is available.
        if let Some(notice) = &mut self.preview_notice {
            let message = tr("Clock preview stopped because the source, selection or fonts changed.");
            let response = ui.label(message);
            if matches!(notice, StopNotice::New) {
                a11y::announce(&response, message);
                *notice = StopNotice::Shown;
            }
        }
    }

    fn preview_content(
        &mut self,
        ui: &mut egui::Ui,
        ds: &DocState,
        scope: Option<SuggestionScope>,
        viewport: egui::ViewportId,
        now: f64,
        worker: &mut WatchfaceWorker,
    ) {
        let Some(active) = self.active else {
            self.invalidate_preview();
            return;
        };
        if file_access::automated()
            || ds.selection.as_slice() != self.candidates.map(|c| c.root.id)
            || recheck(ds, &self.source, self.uid, self.page, self.source_revision).is_err()
        {
            self.invalidate_preview();
            return;
        }
        let scope = scope.filter(|_| !ui.input(|i| i.viewport().focused == Some(false)));
        let Some(scope) = scope else {
            if let Some(player) = &mut self.preview {
                player.transport.suspend();
            }
            return;
        };
        let owner = Owner {
            viewport,
            modal: scope.modal,
            focus: scope.focus,
            selection: ds.source_and_selection_revision().1,
            fonts: figcraft_text::layout_generation(),
        };
        if self.preview.as_mut().is_some_and(|p| !p.transport.resume_owner(owner)) {
            self.invalidate_preview();
        }
        let Some(mut player) = self.preview.take() else {
            if ui.add_enabled(!worker.busy(), egui::Button::new(tr("Preview clock"))).clicked() {
                self.preview_notice = None;
                self.preview = Some(Box::new(Player { transport: Transport::new(owner), mode: Mode::Active, pending: None, failed: false }));
                ui.ctx().request_repaint();
            }
            return;
        };
        if ui.button(tr("Close clock preview")).clicked() {
            return;
        }
        player.transport.tick(ui.ctx().viewport_id(), ui.ctx().cumulative_frame_nr(), now);
        let was_failed = player.failed;
        ui.add_enabled_ui(!was_failed, |ui| player.controls(ui));
        let face = self.candidates[if player.mode == Mode::Active { active } else { 1 - active }];
        player.update(ui.ctx(), self, face, worker);
        if player.failed {
            let message = tr("Could not render this clock. Check the frame, text bindings and fonts.");
            let response = ui.label(message);
            if !was_failed {
                a11y::announce(&response, message);
            }
            if ui.button(tr("Retry preview")).clicked() {
                player.failed = false;
                ui.ctx().request_repaint();
            }
        } else if let Some((text, texture, mode)) = &player.transport.display {
            let label = match mode {
                Mode::Active => trf("Rendered ACTIVE time {time}", &[("time", text)]),
                Mode::Aod => trf("Rendered AOD time {time}", &[("time", text)]),
            };
            ui.label(&label);
            a11y::image(&ui.image((texture.id(), egui::Vec2::splat(180.))), &label);
        } else {
            ui.label(tr("Rendering clock…"));
        }
        if player.transport.clock.is_playing() {
            crate::repaint_in(ui.ctx(), 1. / 30.);
        }
        self.preview = Some(player);
    }
}
