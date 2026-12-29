//! Playback and the lifetime of one window's read-only dial texture.
use figcraft_engine::watchface_preview::{
    core::Mode,
    owner::{PreviewGate, Stamp},
    playback::Playback,
};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Owner {
    pub(super) viewport: egui::ViewportId,
    pub(super) modal: u64,
    pub(super) focus: u64,
    pub(super) selection: u64,
    pub(super) fonts: u64,
}

pub(super) struct Transport {
    pub(super) owner: Owner,
    pub(super) clock: Playback,
    pub(super) gate: PreviewGate,
    pub(super) display: Option<(String, egui::TextureHandle, Mode)>,
    last: Option<Duration>,
    frame: Option<(egui::ViewportId, u64)>,
}

impl Transport {
    pub(super) fn new(owner: Owner) -> Self {
        Self { owner, clock: Playback::default(), gate: PreviewGate::default(), display: None, last: None, frame: None }
    }

    pub(super) fn resume_owner(&mut self, owner: Owner) -> bool {
        if self.owner != (Owner { focus: self.owner.focus, ..owner }) {
            return false;
        }
        // A focus change can happen entirely between two draws of this viewport.
        if self.owner.focus != owner.focus {
            self.suspend();
            self.owner = owner;
        }
        true
    }

    pub(super) fn suspend(&mut self) {
        self.last = None;
        self.gate.close();
    }

    pub(super) fn tick(&mut self, viewport: egui::ViewportId, frame: u64, now: f64) {
        if viewport != self.owner.viewport || self.frame == Some((viewport, frame)) {
            return;
        }
        self.frame = Some((viewport, frame));
        let Ok(now) = Duration::try_from_secs_f64(now) else {
            self.last = None;
            return;
        };
        if let Some(previous) = self.last.replace(now) {
            if let Some(elapsed) = now.checked_sub(previous) {
                self.clock.advance(elapsed);
            } else {
                self.last = None;
            }
        }
    }

    pub(super) fn requested(&self) -> String {
        let s = self.clock.millis_of_day() / 1000;
        format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    }

    pub(super) fn seek(&mut self, seconds: u32) {
        let s = i64::from(seconds);
        if self.clock.seek(s / 3600, s / 60 % 60, s % 60, 0).is_ok() {
            self.gate.close();
        }
    }

    pub(super) fn pause(&mut self) {
        self.clock.pause();
        self.gate.close();
    }

    pub(super) fn close(&mut self) {
        self.gate.close();
        self.display = None;
    }

    pub(super) fn publish(&mut self, ctx: &egui::Context, stamp: Stamp, mode: Mode, text: String, pixels: egui::ColorImage) {
        if self.gate.accepts(stamp) {
            let texture = ctx.load_texture("watchface-preview", pixels, egui::TextureOptions::LINEAR);
            self.display = Some((text, texture, mode));
            self.gate.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrameClock;
    use figcraft_engine::watchface_preview::owner::Identity;

    fn owner() -> Owner {
        Owner { viewport: egui::ViewportId::from_hash_of("detached"), modal: 8, focus: 9, selection: 2, fonts: 7 }
    }

    fn identity() -> Identity {
        Identity { uid: 1, revision: 2, page_id: 3, root_id: 4, root_guid: 5 }
    }

    #[test]
    fn only_one_step_per_owner_frame() {
        let mut clock = FrameClock::default();
        let mut t = Transport::new(owner());
        t.clock.play();
        let start = t.clock.millis_of_day();
        clock.set_test_now(Some(1.0));
        t.tick(owner().viewport, 3, clock.now());
        clock.set_test_now(Some(1.25));
        t.tick(egui::ViewportId::ROOT, 4, clock.now());
        assert_eq!(t.clock.millis_of_day(), start);
        t.tick(owner().viewport, 4, clock.now());
        clock.set_test_now(Some(1.75));
        t.tick(owner().viewport, 4, clock.now());
        assert_eq!(t.clock.millis_of_day(), start + 250);
        t.tick(owner().viewport, 5, clock.now());
        assert_eq!(t.clock.millis_of_day(), start + 750);
    }

    #[test]
    fn seek_pause_and_close_reject_old_pixels() {
        let mut t = Transport::new(owner());
        t.clock.play();
        let first = t.gate.request(identity(), None).unwrap();
        t.seek(3600);
        assert!(!t.gate.accepts(first));
        assert_eq!(t.clock.millis_of_day(), 3_600_000);
        let next = t.gate.request(identity(), None).unwrap();
        t.pause();
        assert!(!t.gate.accepts(next));
        t.tick(owner().viewport, 1, 10.);
        t.tick(owner().viewport, 2, 100.);
        assert_eq!(t.clock.millis_of_day(), 3_600_000);
        let last = t.gate.request(identity(), None).unwrap();
        t.close();
        assert!(!t.gate.accepts(last));
    }

    #[test]
    fn accepted_pixels_keep_the_rendered_minute_when_the_clock_runs_ahead() {
        let mut t = Transport::new(owner());
        t.seek(9 * 3600 + 59 * 60 + 59);
        t.clock.play();
        t.tick(owner().viewport, 2, 1.);
        let stamp = t.gate.request(identity(), None).unwrap();
        t.tick(owner().viewport, 3, 2.);
        assert_eq!(t.requested(), "10:00:00");
        let ctx = egui::Context::default();
        // A synthetic pixel checks the handoff to a texture, without invoking the renderer.
        let pixel = || egui::ColorImage::filled([1, 1], egui::Color32::WHITE);
        t.publish(&ctx, stamp, Mode::Aod, "09:59".into(), pixel());
        assert_eq!(t.display.as_ref().map(|d| d.0.as_str()), Some("09:59"));
        let stale = t.gate.request(identity(), None).unwrap();
        t.seek(0);
        t.publish(&ctx, stale, Mode::Active, "10:00".into(), pixel());
        assert_eq!(t.display.as_ref().map(|d| d.0.as_str()), Some("09:59"));
        assert_eq!(t.display.as_ref().map(|d| d.2), Some(Mode::Aod));
        assert_eq!(t.requested(), "00:00:00");
    }

    #[test]
    fn invalid_clock_samples_do_not_bridge_a_gap() {
        for bad in [f64::NAN, f64::INFINITY, -1., f64::MAX, 1.] {
            let mut t = Transport::new(owner());
            t.clock.play();
            let start = t.clock.millis_of_day();
            for (frame, now) in [10., bad, 30., 30.25].into_iter().enumerate() {
                t.tick(owner().viewport, frame as u64, now);
            }
            assert_eq!(t.clock.millis_of_day(), start + 250, "sample {bad}");
        }
    }

    #[test]
    fn focus_gap_keeps_position_but_invalidates_pixels_and_elapsed_time() {
        let mut t = Transport::new(owner());
        t.seek(123);
        t.clock.play();
        t.tick(owner().viewport, 1, 1.);
        let before = t.gate.request(identity(), None).unwrap();
        let regained = Owner { focus: 12, ..owner() };
        assert!(t.resume_owner(regained));
        assert!(!t.gate.accepts(before));
        t.tick(regained.viewport, 2, 300.);
        assert_eq!(t.clock.millis_of_day(), 123_000);
        t.tick(regained.viewport, 3, 301.);
        assert_eq!(t.clock.millis_of_day(), 124_000);
        t.pause();
        t.suspend();
        assert!(t.resume_owner(regained));
        t.tick(regained.viewport, 4, 600.);
        assert!(!t.clock.is_playing());
        assert_eq!(t.clock.millis_of_day(), 124_000);
        assert!(!t.resume_owner(Owner { selection: 42, ..regained }));
        assert!(!t.resume_owner(Owner { modal: 42, ..regained }));
        assert!(!t.resume_owner(Owner { fonts: 42, ..regained }));
    }

    #[test]
    fn switching_mode_discards_a_late_frame_without_resetting_time() {
        let mut t = Transport::new(owner());
        t.seek(123);
        let stamp = t.gate.request(identity(), None).unwrap();
        t.close();
        let ctx = egui::Context::default();
        t.publish(&ctx, stamp, Mode::Active, "00:02".into(), egui::ColorImage::filled([1, 1], egui::Color32::WHITE));
        assert!(t.display.is_none());
        assert_eq!(t.clock.millis_of_day(), 123_000);
    }
}
