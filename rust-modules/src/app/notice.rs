//! The short notice drawn top right over every page ([`crate::jf::refresh`] holds its words).
use crate::ui::consts::{MARGIN_X, SCR_W};
use crate::ui::label::Label;
use crate::ui::widgets::Spinner;
use crate::ui::{theme, Env, Painter, Rect, View};
use std::ffi::CString;
use std::sync::OnceLock;
use std::time::Instant;

const W: f32 = 640.0;
/// The box around the spinner and its one word.
const BUSY_W: f32 = 340.0;
const H: f32 = 80.0;
const PAD: f32 = 24.0;

pub(super) fn draw() {
    let Some((text, busy)) = crate::jf::refresh::notice() else { return };
    let Ok(text) = CString::new(text) else { return };
    let w = if busy { BUSY_W } else { W };
    let r = Rect::new(SCR_W - MARGIN_X - w, 60.0, w, H);
    let p = Painter::root();
    p.rect(r, 20.0, theme::PANEL_TOP, theme::PANEL_BOT, 0.0);
    let mut x = r.x + PAD;
    if busy {
        static CLOCK: OnceLock<Instant> = OnceLock::new();
        let ms = CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u32;
        let radius = Spinner::R_PAGE;
        Spinner::new(x + radius, r.y + H * 0.5, radius).phase(ms).tint(theme::TEXT_PRIMARY).draw(&Env::inert(), p);
        x += 2.0 * radius + PAD;
    }
    Label::new(text.as_ptr(), theme::size::BODY, theme::TEXT_PRIMARY)
        .bold()
        .draw(p, Rect::new(x, r.y + 23.0, r.x + r.w - PAD - x, 34.0));
}
