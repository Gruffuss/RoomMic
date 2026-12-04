// Live levels and recent events for the settings window's Live card.
// The engine thread writes; the window reads while it is open.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};

use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::aec::SAMPLE_RATE;

// Peaks since the window last read them, as f32 bits (non-negative floats
// order the same as their bits, so fetch_max works on them).
static MIC_PEAK: AtomicU32 = AtomicU32::new(0);
static OUT_PEAK: AtomicU32 = AtomicU32::new(0);
static BUFFERS: [AtomicUsize; 3] = [AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)];
static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());
const KEEP: usize = 8;

#[derive(Clone, PartialEq)]
pub struct Event {
    pub time: String,
    pub text: String,
    pub error: bool,
}

fn peak(samples: &[f32]) -> u32 {
    samples.iter().fold(0f32, |m, s| m.max(s.abs())).to_bits()
}

/// One processed frame: the raw mic and what was sent.
pub fn frame(mic: &[f32], sent: &[f32]) {
    MIC_PEAK.fetch_max(peak(mic), Relaxed);
    OUT_PEAK.fetch_max(peak(sent), Relaxed);
}

/// Samples waiting in the mic, speaker-reference and output queues as a frame
/// is taken; the window shows the most seen since its last read.
pub fn queues(mic: usize, reference: usize, out: usize) {
    for (slot, v) in BUFFERS.iter().zip([mic, reference, out]) {
        slot.fetch_max(v, Relaxed);
    }
}

/// Peak levels (0..1) of mic in and clean out since the last call.
pub fn take_peaks() -> (f32, f32) {
    (f32::from_bits(MIC_PEAK.swap(0, Relaxed)), f32::from_bits(OUT_PEAK.swap(0, Relaxed)))
}

/// Most audio waiting in the mic, speaker reference and output queues since
/// the last call, in milliseconds.
pub fn take_queues_ms() -> [usize; 3] {
    BUFFERS.each_ref().map(|b| b.swap(0, Relaxed) * 1000 / SAMPLE_RATE)
}

/// Records an event; a repeat of the newest one is dropped.
pub fn event(text: impl Into<String>, error: bool) {
    let text = text.into();
    let t = unsafe { GetLocalTime() };
    let time = format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond);
    let mut events = EVENTS.lock().unwrap();
    if events.front().is_some_and(|e| e.text == text) {
        return;
    }
    events.push_front(Event { time, text, error });
    events.truncate(KEEP);
}

/// Newest first.
pub fn events() -> Vec<Event> {
    EVENTS.lock().unwrap().iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peaks_hold_the_max_until_taken() {
        take_peaks();
        frame(&[0.1, -0.5], &[0.2]);
        frame(&[0.3], &[-0.05]);
        assert_eq!(take_peaks(), (0.5, 0.2));
        assert_eq!(take_peaks(), (0.0, 0.0));
    }

    #[test]
    fn events_skip_repeats_and_keep_the_newest() {
        for i in 0..KEEP + 3 {
            event(format!("e{i}"), false);
            event(format!("e{i}"), false);
        }
        let all = events();
        assert_eq!(all.len(), KEEP);
        assert_eq!(all[0].text, format!("e{}", KEEP + 2));
    }
}
