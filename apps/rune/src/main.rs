//! Rune shell rendering the reused session timeline through a DSH host.

use rune::{Cx, El, Tx, Waker, col, row, text};

use host::DshState;
use model::adapter::{SESSION_ID, fixture_transcript};

mod host;
mod model;
mod p0_apis;

/// Fixed wall-clock base so headless snapshots are deterministic.
pub(crate) const NOW_MS_BASE: i64 = 1_700_000_000_000;

fn setup(s: &mut DshState, waker: Waker) {
  let headless = std::env::args().any(|a| {
    a == "--snap" || a == "--trace" || a == "--frames" || a == "--tree" || a == "--script"
  });
  s.view.setup(waker, headless);
}

fn poll(s: &mut DshState, now: f64, tx: &mut Tx) -> bool {
  s.clock = now;
  s.now_ms = NOW_MS_BASE + (now * 1000.0) as i64;
  session_view::poll(s, now, tx)
}

fn view(s: &DshState, cx: &mut Cx<DshState>) -> El {
  session_view::scroller::set_device_scale(cx.env().scale);
  let p = session_view::palette::pal(cx.system_dark());
  let panel = col()
    .key("dsh-panel")
    .w_full()
    .h_full()
    .radius(10.0)
    .fill(p.bg_base)
    .clip_soft(0.0)
    .child(
      row()
        .key("dsh-header")
        .w_full()
        .h(46.0)
        .pl(14.0)
        .center_y()
        .child(text("DSH").color(p.text)),
    )
    .child(
      col()
        .key("dsh-timeline")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .child(session_view::read_only(
          s,
          &p,
          SESSION_ID,
          Some(&s.transcript),
        )),
    );

  col()
    .key("dsh-root")
    .w_full()
    .h_full()
    .fill(p.bg_deep)
    .padding(8.0)
    .child(panel)
    .children(session_view::overlays(s, &p, cx))
}

fn main() {
  let spec = rune::AppSpec {
    scenes: &[("session", |s: &mut DshState| {
      s.transcript = fixture_transcript()
    })],
    fonts: rune_theme_opencode::FONTS,
    families: rune_theme_opencode::FAMILIES,
    setup: Some(setup),
    poll: Some(poll),
    ..rune::AppSpec::new("DSH (Rune)", (1280.0, 820.0), DshState::fresh, view)
  };
  rune::run(spec);
}
