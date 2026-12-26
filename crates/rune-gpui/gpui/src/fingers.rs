//! Finger scrolling at an even pace.
//!
//! Once a page draws, Rune hands scroll events over with the frames: none for 30 ms, then two at
//! once. The shell measures a swipe's speed by when its events come, as GPUI passes them on right
//! away, and takes a gap for lifted fingers. Glides were up to three times too long or short for it.
//! So this keeps the movement by the time it was made, and plays it back a little later.
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::window::Frame;
use crate::{
    App, Pixels, Point, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, Window, point,
};

/// Between two events for the shell.
const STEP: Duration = Duration::from_millis(8);
/// On top of a frame, how far playback stays behind the fingers. Less, and it runs out of movement
/// before Rune brings more.
const SLACK: Duration = Duration::from_millis(4);

pub(crate) struct Fingers {
    /// Where the scroll events go.
    pub frame: Rc<Frame>,
    pub node: usize,
    /// How far the fingers had moved, and when.
    track: VecDeque<(Instant, Point<Pixels>)>,
    /// How much of that was played.
    played: Point<Pixels>,
    /// The last time it was.
    at: Instant,
    lifted: bool,
}

/// The distance along `track` at `at`.
fn along(track: &VecDeque<(Instant, Point<Pixels>)>, at: Instant) -> Point<Pixels> {
    let next = track.partition_point(|(time, _)| *time <= at);
    let Some(&(from, start)) = next.checked_sub(1).and_then(|i| track.get(i)) else {
        return track.front().map_or(Point::default(), |(_, p)| *p);
    };
    let Some(&(to, end)) = track.get(next) else {
        return start;
    };
    let part = (at - from).as_secs_f32() / (to - from).as_secs_f32();
    point(
        start.x + (end.x - start.x) * part,
        start.y + (end.y - start.y) * part,
    )
}

impl Window {
    /// The fingers moved by `delta` at `time`, over `node` of `frame`.
    pub(crate) fn fingers_moved(
        &mut self,
        (frame, node): (Rc<Frame>, usize),
        delta: Point<Pixels>,
        time: Instant,
        lifted: bool,
        cx: &mut App,
    ) {
        let idle = self.fingers.is_none();
        let fingers = self.fingers.get_or_insert_with(|| Fingers {
            frame: frame.clone(),
            node,
            // The first movement took about as long as the next ones.
            track: VecDeque::from([(time - STEP, Point::default())]),
            played: Point::default(),
            at: time,
            lifted,
        });
        (fingers.frame, fingers.node, fingers.lifted) = (frame, node, lifted);
        if let Some(&(last, at)) = fingers.track.back() {
            let time = time.max(last + Duration::from_micros(1));
            fingers
                .track
                .push_back((time, point(at.x + delta.x, at.y + delta.y)));
        }
        if idle {
            let id = self.id();
            cx.scrolled = Some(id);
            // Only to wake the app: `play_fingers` runs ahead of every task.
            cx.spawn(async move |cx| {
                let playing = |cx: &mut App| {
                    cx.with_window(id, |window, _| window.fingers.is_some())
                        .unwrap_or(false)
                };
                while cx.update(playing) {
                    cx.background_executor().timer(STEP / 2).await;
                }
            })
            .detach();
        }
    }

    /// Passes on the movement that is due. It goes before the tasks that are ready, as one of them
    /// may be the shell's own that takes the silence so far for lifted fingers.
    pub(crate) fn play_fingers(&mut self, cx: &mut App) {
        let lag = self.refresh_interval(cx).unwrap_or_default() + SLACK;
        let now = Instant::now();
        let Some(fingers) = &mut self.fingers else {
            return;
        };
        if now - fingers.at < STEP {
            return;
        }
        fingers.at = now;
        let at = now - lag;
        let to = along(&fingers.track, at);
        let delta = point(to.x - fingers.played.x, to.y - fingers.played.y);
        fingers.played = to;
        while fingers.track.get(1).is_some_and(|(time, _)| *time <= at) {
            fingers.track.pop_front();
        }
        let done = fingers.track.len() == 1;
        let (frame, node, lifted) = (fingers.frame.clone(), fingers.node, fingers.lifted);
        if delta != Point::default() {
            self.play(&frame, node, delta, TouchPhase::Moved, cx);
        }
        if done {
            self.fingers = None;
            if lifted {
                self.play(&frame, node, Point::default(), TouchPhase::Ended, cx);
            }
        }
    }
    fn play(
        &mut self,
        frame: &Rc<Frame>,
        node: usize,
        delta: Point<Pixels>,
        touch_phase: TouchPhase,
        cx: &mut App,
    ) {
        let event = ScrollEvent {
            position: self.pointer(),
            delta: ScrollDelta::Pixels(delta),
            modifiers: self.modifiers(),
            touch_phase,
            source: ScrollSource::Pointer,
        };
        self.scroll_in(frame.clone(), node, &event, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::px;

    #[test]
    fn movement_is_spread_over_the_time_it_took() {
        let start = Instant::now();
        let ms = |ms| start + Duration::from_millis(ms);
        let track = VecDeque::from([
            (ms(0), Point::default()),
            (ms(10), point(px(0.), px(20.))),
            (ms(30), point(px(4.), px(60.))),
        ]);
        let y = |at| along(&track, at).y;
        assert_eq!(y(ms(5)), px(10.));
        assert_eq!(along(&track, ms(20)), point(px(2.), px(40.)));
        // It waits for more, rather than guess.
        assert_eq!(y(ms(50)), px(60.));
    }
}
