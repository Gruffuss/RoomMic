// Audio engine: manages AEC processing and audio threads.
// Runs on its own thread; receives commands from the tray via crossbeam channel.
//
// The reference pipeline (loopback-capture + render) can stay alive while idle
// so Pause/Resume does not rebuild all long-lived resources every time.
// Mic capture still stops on Pause so the real microphone is released.
//
// Resume latency: ~50-100 ms (concurrent WASAPI init across all three threads).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, select_biased, unbounded};

use crate::aec::{AecProcessor, FRAME_SIZE, SAMPLE_RATE};

use crate::audio::device;
use crate::sync::{AudioProducer, AudioRingBuf};
use crate::tray::TrayState;
use crate::usbip_mic;

pub enum EngineCommand {
    SetMicDevice(String),
    SetSpeakerDevice(String),
    SetOutputDevice(String),
    RefreshDevices,
    /// Pause processing and release the real microphone.
    /// Long-lived reference/AEC resources may stay warm to keep memory stable.
    Pause,
    /// Resume processing, restarting the microphone if needed.
    /// Sent by the selected output when a program begins recording.
    Resume,
    /// Turn echo cancellation on or off. Off sends the raw mic to the output
    /// while the AEC keeps adapting, so turning it back on is immediate.
    SetAecEnabled(bool),
    /// Turn auto volume (WebRTC's adaptive gain) on or off.
    SetAutoVolume(bool),
    /// Noise suppression level, an index into aec::NOISE_LEVELS (0 = off).
    SetNoise(u8),
    /// Partner link: ask a found copy to pair, answer a request, or unpair.
    PairWith(u64),
    AcceptPair(u64),
    DeclinePair,
    CancelPair,
    Unpair,
    Shutdown,
}

/// The frame sent to the output: the processed one, or the raw mic when
/// echo cancellation is switched off.
fn output_frame<'a>(aec_enabled: bool, mic: &'a [f32], processed: &'a [f32]) -> &'a [f32] {
    if aec_enabled { processed } else { mic }
}

pub struct AudioEngine {
    cmd_rx: Receiver<EngineCommand>,
    state: Arc<Mutex<TrayState>>,
    verbose: bool,
    usbip_available: bool,
    output: RecordingOutput,
    link: Option<Arc<crate::partner::link::Link>>,
}

enum OutputMode {
    Cable {
        stop: Arc<AtomicBool>,
        monitor: Option<JoinHandle<()>>,
    },
    Usb {
        _server: usbip_mic::Server,
        producer: AudioProducer,
    },
}

// Each output has its own activity channel so late events from a stopped
// monitor or disconnected server cannot start the mic for a different output.
struct RecordingOutput {
    mode: OutputMode,
    events: Receiver<EngineCommand>,
}

impl RecordingOutput {
    fn start(
        output_id: Option<String>,
        state: Arc<Mutex<TrayState>>,
        verbose: bool,
    ) -> Result<Self> {
        let (tx, events) = unbounded();
        let mode = if output_id.as_deref() == Some(usbip_mic::OUTPUT_ID) {
            let (producer, consumer) = AudioRingBuf::new(SAMPLE_RATE / 5).split();
            let server = usbip_mic::Server::start(
                usbip_mic::PORT,
                consumer,
                move |active| {
                    let _ = tx.send(if active {
                        EngineCommand::Resume
                    } else {
                        EngineCommand::Pause
                    });
                },
                verbose,
            )
            .with_context(|| {
                format!(
                    "Could not start the USB/IP microphone on 127.0.0.1:{}",
                    usbip_mic::PORT
                )
            })?;
            // The driver connects back to the server, so attach off this thread.
            thread::spawn(move || {
                if let Err(e) = usbip_mic::ensure_attached() {
                    crate::live::event(format!("USB mic attach failed: {e:#}"), true);
                    eprintln!("USB/IP mic attach failed: {e:#}");
                }
            });
            OutputMode::Usb {
                _server: server,
                producer,
            }
        } else {
            let stop = Arc::new(AtomicBool::new(false));
            let monitor_stop = stop.clone();
            let monitor = thread::Builder::new()
                .name("session-monitor".into())
                .spawn(move || {
                    crate::audio::session_monitor::session_monitor_loop(
                        output_id,
                        tx,
                        state,
                        monitor_stop,
                        verbose,
                    );
                })?;
            OutputMode::Cable {
                stop,
                monitor: Some(monitor),
            }
        };
        Ok(Self { mode, events })
    }
}

impl Drop for RecordingOutput {
    fn drop(&mut self) {
        if let OutputMode::Cable { stop, monitor } = &mut self.mode {
            stop.store(true, Ordering::Relaxed);
            if let Some(monitor) = monitor.take() {
                let _ = monitor.join();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// RefPipeline: loopback-capture + render threads.
// ---------------------------------------------------------------------------

struct RefPipeline {
    ref_thread: Option<JoinHandle<Result<()>>>,
    out_thread: Option<JoinHandle<Result<()>>>,
    ref_cons: crate::sync::AudioConsumer,
    out_prod: Option<AudioProducer>,
    stop: Arc<AtomicBool>,
}

impl RefPipeline {
    fn new(speaker_id: &str, output_id: &str, paused: Arc<AtomicBool>) -> Result<Self> {
        let buf_capacity = SAMPLE_RATE / 5; // 200 ms

        let ref_ring = AudioRingBuf::new(buf_capacity);
        let (ref_prod, ref_cons) = ref_ring.split();

        let stop = Arc::new(AtomicBool::new(false));

        let stop_ref = stop.clone();
        let paused_ref = paused.clone();
        let speaker_id = speaker_id.to_string();
        let ref_thread = thread::Builder::new()
            .name("loopback-capture".into())
            .spawn(move || {
                let _com = device::com_init().expect("COM init failed in loopback thread");
                crate::audio::loopback::loopback_loop(&speaker_id, ref_prod, stop_ref, paused_ref)
            })?;

        let mut pipeline = Self {
            ref_thread: Some(ref_thread),
            out_thread: None,
            ref_cons,
            out_prod: None,
            stop,
        };

        if output_id != usbip_mic::OUTPUT_ID {
            let (producer, consumer) = AudioRingBuf::new(buf_capacity).split();
            let stop_out = pipeline.stop.clone();
            let output_id = output_id.to_string();
            pipeline.out_thread = Some(thread::Builder::new().name("render".into()).spawn(
                move || {
                    let _com = device::com_init().expect("COM init failed in render thread");
                    crate::audio::render::render_loop(&output_id, consumer, stop_out, paused)
                },
            )?);
            pipeline.out_prod = Some(producer);
        }
        Ok(pipeline)
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.ref_thread.take() {
            if let Err(e) = h.join().unwrap_or(Ok(())) {
                eprintln!("[error] loopback thread: {:#}", e);
            }
        }
        if let Some(h) = self.out_thread.take() {
            if let Err(e) = h.join().unwrap_or(Ok(())) {
                eprintln!("[error] render thread: {:#}", e);
            }
        }
    }

    fn is_finished(&self) -> bool {
        self.ref_thread.as_ref().map_or(true, |h| h.is_finished())
            || self.out_thread.as_ref().is_some_and(|h| h.is_finished())
    }
}

impl Drop for RefPipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// MicCapture: mic-capture thread.
// ---------------------------------------------------------------------------

struct MicCapture {
    thread: Option<JoinHandle<Result<()>>>,
    cons: crate::sync::AudioConsumer,
    stop: Arc<AtomicBool>,
}

impl MicCapture {
    fn new(mic_id: &str) -> Result<Self> {
        let buf_capacity = SAMPLE_RATE / 5;
        let mic_ring = AudioRingBuf::new(buf_capacity);
        let (mic_prod, mic_cons) = mic_ring.split();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_mic = stop.clone();
        let mic_id_owned = mic_id.to_string();

        let thread = thread::Builder::new()
            .name("mic-capture".into())
            .spawn(move || {
                let _com = device::com_init().expect("COM init failed in mic thread");
                crate::audio::capture::capture_loop(&mic_id_owned, mic_prod, stop_mic)
            })?;

        Ok(Self {
            thread: Some(thread),
            cons: mic_cons,
            stop,
        })
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            if let Err(e) = h.join().unwrap_or(Ok(())) {
                eprintln!("[error] mic-capture thread: {:#}", e);
            }
        }
    }

    fn is_finished(&self) -> bool {
        self.thread.as_ref().map_or(true, |h| h.is_finished())
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// AudioEngine
// ---------------------------------------------------------------------------

impl AudioEngine {
    pub fn new(
        cmd_rx: Receiver<EngineCommand>,
        state: Arc<Mutex<TrayState>>,
        verbose: bool,
        usbip_available: bool,
        link: Option<Arc<crate::partner::link::Link>>,
    ) -> Result<Self> {
        let output_id = state.lock().unwrap().current_output_id.clone();
        let output = RecordingOutput::start(output_id, state.clone(), verbose)?;
        Ok(Self {
            cmd_rx,
            state,
            verbose,
            usbip_available,
            output,
            link,
        })
    }

    fn auto_mic_id(capture: &[device::DeviceInfo]) -> Option<String> {
        match device::default_capture_device_id() {
            Ok(default_id) => capture
                .iter()
                .find(|d| d.id == default_id)
                .and_then(|d| (!device::is_auto_mic_excluded(&d.name)).then(|| default_id.clone()))
                .or_else(|| device::find_real_capture_device(capture).ok()),
            Err(_) => device::find_real_capture_device(&capture).ok(),
        }
    }

    fn auto_speaker_id(render: &[device::DeviceInfo]) -> Option<String> {
        match device::default_render_device_id() {
            Ok(default_id) => render
                .iter()
                .find(|d| d.id == default_id)
                .and_then(|d| {
                    (!device::is_auto_speaker_excluded(&d.name)).then(|| default_id.clone())
                })
                .or_else(|| device::find_real_render_device(render).ok()),
            Err(_) => device::find_real_render_device(render).ok(),
        }
    }

    fn auto_output_id(&self, render: &[device::DeviceInfo]) -> Option<String> {
        device::find_auto_output(render, self.usbip_available).ok()
    }

    fn refresh_devices_preserving(
        &self,
        current_mic: Option<&str>,
        current_speaker: Option<&str>,
        current_output: Option<&str>,
    ) -> (Option<String>, Option<String>, Option<String>) {
        let capture_result = device::list_capture_devices();
        let render_result = device::list_render_devices();

        let (capture, render, preferred_mic, preferred_speaker, preferred_output) = {
            let st = self.state.lock().unwrap();
            (
                capture_result.unwrap_or_else(|_| st.capture_devices.clone()),
                render_result.unwrap_or_else(|_| st.render_devices.clone()),
                st.preferred_mic_id.clone(),
                st.preferred_speaker_id.clone(),
                st.preferred_output_id.clone(),
            )
        };

        let mic_id = match preferred_mic.as_deref() {
            Some(id) if capture.iter().any(|d| d.id == id) => Some(id.to_string()),
            Some(_) => None,
            None => current_mic
                .filter(|id| capture.iter().any(|d| d.id == *id))
                .map(str::to_string)
                .or_else(|| Self::auto_mic_id(&capture)),
        };
        let speaker_id = match preferred_speaker.as_deref() {
            Some(id) if render.iter().any(|d| d.id == id) => Some(id.to_string()),
            Some(_) => None,
            None => current_speaker
                .filter(|id| render.iter().any(|d| d.id == *id))
                .map(str::to_string)
                .or_else(|| Self::auto_speaker_id(&render)),
        };
        let output_id = match preferred_output.as_deref() {
            Some(id) if device::output_present(&render, id) => Some(id.to_string()),
            Some(_) => None,
            None => current_output
                .filter(|id| device::output_present(&render, id))
                .map(str::to_string)
                .or_else(|| self.auto_output_id(&render)),
        };

        let mut st = self.state.lock().unwrap();
        st.capture_devices = capture;
        st.render_devices = render;
        st.current_mic_id = mic_id.clone();
        if st.preferred_mic_id.is_none() {
            st.preferred_mic_id = mic_id.clone();
        }
        st.current_speaker_id = speaker_id.clone();
        if st.preferred_speaker_id.is_none() {
            st.preferred_speaker_id = speaker_id.clone();
        }
        st.current_output_id = output_id.clone();
        if st.preferred_output_id.is_none() {
            st.preferred_output_id = output_id.clone();
        }

        (mic_id, speaker_id, output_id)
    }

    fn start_ref_pipeline(
        &self,
        speaker_id: &Option<String>,
        output_id: &Option<String>,
        ref_pipe: &mut Option<RefPipeline>,
        paused_flag: Arc<AtomicBool>,
        context: &str,
    ) {
        if ref_pipe.is_some() {
            return;
        }

        if let (Some(spk), Some(out)) = (speaker_id, output_id) {
            match RefPipeline::new(spk, out, paused_flag) {
                Ok(p) => {
                    *ref_pipe = Some(p);
                    if self.verbose {
                        eprintln!("[engine] Reference pipeline {context}.");
                    }
                }
                Err(e) => {
                    crate::live::event(format!("Could not open the speaker or output: {e:#}"), true);
                    if self.verbose {
                        eprintln!(
                            "[engine] Failed to start reference pipeline {context}: {:#}",
                            e
                        );
                    }
                }
            }
        }
    }

    fn ensure_mic_capture(
        &self,
        mic_id: &mut Option<String>,
        speaker_id: &mut Option<String>,
        output_id: &mut Option<String>,
        ref_pipe: &Option<RefPipeline>,
        mic_capture: &mut Option<MicCapture>,
        processor: &mut Option<AecProcessor>,
    ) -> Result<()> {
        if mic_capture.is_some() || ref_pipe.is_none() {
            return Ok(());
        }

        if mic_id.is_none() {
            let (new_mic, new_spk, new_out) = self.refresh_devices_preserving(
                mic_id.as_deref(),
                speaker_id.as_deref(),
                output_id.as_deref(),
            );
            *mic_id = new_mic;
            *speaker_id = new_spk;
            *output_id = new_out;
        }

        let Some(mic) = mic_id.as_deref() else {
            crate::live::event("Waiting for a microphone", false);
            if self.verbose {
                eprintln!("[engine] Waiting for microphone device...");
            }
            return Ok(());
        };

        match MicCapture::new(mic) {
            Ok(mc) => {
                *mic_capture = Some(mc);
                if processor.is_none() {
                    *processor = Some(AecProcessor::new());
                }
            }
            Err(e) => {
                crate::live::event(format!("Could not open the microphone: {e:#}"), true);
                if self.verbose {
                    eprintln!("[engine] Failed to start mic-capture: {:#}", e);
                }
            }
        }

        Ok(())
    }

    fn ensure_running(
        &self,
        mic_id: &mut Option<String>,
        speaker_id: &mut Option<String>,
        output_id: &mut Option<String>,
        ref_pipe: &mut Option<RefPipeline>,
        mic_capture: &mut Option<MicCapture>,
        processor: &mut Option<AecProcessor>,
        paused: bool,
        paused_flag: Arc<AtomicBool>,
    ) -> Result<()> {
        if paused {
            return Ok(());
        }

        self.reap_finished_audio(ref_pipe, mic_capture, processor);

        if ref_pipe.is_none() {
            let (new_mic, new_spk, new_out) = self.refresh_devices_preserving(
                mic_id.as_deref(),
                speaker_id.as_deref(),
                output_id.as_deref(),
            );
            *mic_id = new_mic;
            *speaker_id = new_spk;
            *output_id = new_out;
            self.start_ref_pipeline(
                speaker_id,
                output_id,
                ref_pipe,
                paused_flag.clone(),
                "started",
            );
        }

        self.ensure_mic_capture(
            mic_id,
            speaker_id,
            output_id,
            ref_pipe,
            mic_capture,
            processor,
        )?;

        paused_flag.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn reap_finished_audio(
        &self,
        ref_pipe: &mut Option<RefPipeline>,
        mic_capture: &mut Option<MicCapture>,
        processor: &mut Option<AecProcessor>,
    ) {
        if ref_pipe.as_ref().is_some_and(RefPipeline::is_finished) {
            crate::live::event("Speaker or output stopped; restarting it", true);
            if self.verbose {
                eprintln!("[engine] Reference audio thread exited; rebuilding pipeline.");
            }
            if let Some(mut p) = ref_pipe.take() {
                p.shutdown();
            }
            if let Some(mut mc) = mic_capture.take() {
                mc.shutdown();
            }
            *processor = None;
        }

        if mic_capture.as_ref().is_some_and(MicCapture::is_finished) {
            crate::live::event("Microphone stopped; restarting it", true);
            if self.verbose {
                eprintln!("[engine] Mic capture thread exited; restarting on next run check.");
            }
            if let Some(mut mc) = mic_capture.take() {
                mc.shutdown();
            }
            *processor = None;
        }
    }

    pub fn run(mut self) -> Result<()> {
        let _com = device::com_init()?;

        let (mut mic_id, mut speaker_id, mut output_id) = {
            let st = self.state.lock().unwrap();
            (
                st.current_mic_id.clone(),
                st.current_speaker_id.clone(),
                st.current_output_id.clone(),
            )
        };

        let mut ref_pipe: Option<RefPipeline> = None;
        let mut mic_capture: Option<MicCapture> = None;
        let mut processor: Option<AecProcessor> = Some(AecProcessor::new());

        let mut mic_frame = vec![0.0f32; FRAME_SIZE];
        let mut ref_frame = vec![0.0f32; FRAME_SIZE];
        let mut out_frame = vec![0.0f32; FRAME_SIZE];
        // The partner's mic; zeros without a partner link.
        let mut partner_frame = [0.0f32; FRAME_SIZE];
        let mut partner_max = 0.0f32;
        // ponytail: diagnostic recorder, ROOMMIC_RECORD=<dir> writes 60 s of raw f32 mic/speaker/partner.
        let mut rec: Option<(Vec<std::fs::File>, usize)> = std::env::var_os("ROOMMIC_RECORD").map(|d| {
            let d = std::path::PathBuf::from(d);
            let _ = std::fs::create_dir_all(&d);
            (["mic", "speaker", "partner"].iter().map(|n| std::fs::File::create(d.join(format!("{n}.f32"))).unwrap()).collect(), 18000)
        });
        // The mic is held back until the partner's mic, which arrives later than
        // the partner's voice through the air, leads it: a canceller can only
        // remove an echo whose reference came first. The hold is measured.
        let mut mic_hold = crate::aec::align::MicHold::new();
        let mut frames_processed: u64 = 0;
        let mut last_report = Instant::now();
        let mut paused = true;
        let paused_flag = Arc::new(AtomicBool::new(true));
        // Set on Resume: the first mic frame afterwards realigns the reference.
        let mut resync_ref = false;
        let mut aec_enabled = true;
        let mut cleanup = {
            let st = self.state.lock().unwrap();
            crate::aec::Cleanup::new(st.noise, st.auto_volume)
        };
        // The mic's Windows volume: read every frame for the cancellers and AGC2, set by AGC2.
        // Keyed by the mic id it was opened for, so a mic without one is not reopened every frame.
        let mut mic_volume: (Option<String>, Option<device::MicVolume>) = (None, None);
        // What TrayState last showed, so the lock is taken only on a change.
        let mut published = (true, false);

        // Start long-lived reference threads immediately if devices are known.
        self.start_ref_pipeline(
            &speaker_id,
            &output_id,
            &mut ref_pipe,
            paused_flag.clone(),
            "started (loopback + render)",
        );
        if ref_pipe.is_none() {
            crate::live::event("Waiting for the speaker and output devices", false);
        }
        if ref_pipe.is_none() && self.verbose {
            eprintln!(
                "[engine] Waiting for speaker/output devices (speaker={}, output={})...",
                speaker_id.is_some(),
                output_id.is_some(),
            );
        }

        loop {
            if !paused {
                self.reap_finished_audio(&mut ref_pipe, &mut mic_capture, &mut processor);
                self.ensure_running(
                    &mut mic_id,
                    &mut speaker_id,
                    &mut output_id,
                    &mut ref_pipe,
                    &mut mic_capture,
                    &mut processor,
                    paused,
                    paused_flag.clone(),
                )?;
            }
            // ----------------------------------------------------------------
            // Process commands. While paused or waiting for a reference
            // pipeline, the engine blocks here instead of polling.
            // ----------------------------------------------------------------
            let next_cmd = if paused {
                select_biased! {
                    recv(self.cmd_rx) -> cmd => match cmd {
                        Ok(cmd) => Some(cmd),
                        Err(_) => return Ok(()),
                    },
                    recv(self.output.events) -> event => Some(event.context("Output activity source exited")?),
                }
            } else {
                self.cmd_rx
                    .try_recv()
                    .ok()
                    .or_else(|| self.output.events.try_recv().ok())
            };

            match next_cmd {
                Some(EngineCommand::PairWith(id)) => {
                    if let Some(link) = &self.link {
                        link.request_pair(id);
                    }
                }
                Some(EngineCommand::AcceptPair(id)) => {
                    if let Some(link) = &self.link {
                        link.accept_pair(id);
                    }
                }
                Some(EngineCommand::DeclinePair) => {
                    if let Some(link) = &self.link {
                        link.decline_pair();
                    }
                }
                Some(EngineCommand::CancelPair) => {
                    if let Some(link) = &self.link {
                        link.cancel_pair();
                    }
                }
                Some(EngineCommand::Unpair) => {
                    if let Some(link) = &self.link {
                        link.unpair();
                    }
                }
                Some(EngineCommand::SetNoise(level)) => {
                    self.state.lock().unwrap().noise = level;
                    cleanup.set_noise(level);
                    crate::live::event(format!("Noise suppression: {}", crate::aec::NOISE_LEVELS[level as usize]), false);
                }
                Some(EngineCommand::SetAutoVolume(on)) => {
                    cleanup.set_auto_volume(on);
                    crate::live::event(if on { "Auto volume on" } else { "Auto volume off" }, false);
                }
                Some(EngineCommand::SetAecEnabled(on)) => {
                    aec_enabled = on;
                    crate::live::event(if on { "Echo cancellation on" } else { "Echo cancellation off" }, false);
                    if self.verbose {
                        eprintln!("[engine] Echo cancellation {}", if on { "on" } else { "off" });
                    }
                }

                Some(EngineCommand::Shutdown) => {
                    if let Some(ref mut mc) = mic_capture {
                        mc.shutdown();
                    }
                    if let Some(ref mut p) = ref_pipe {
                        p.shutdown();
                    }
                    return Ok(());
                }

                Some(EngineCommand::SetMicDevice(new_id)) => {
                    if let Some(ref mut mc) = mic_capture {
                        mc.shutdown();
                    }
                    mic_capture = None;
                    processor = None;
                    mic_id = Some(new_id.clone());
                    {
                        let mut st = self.state.lock().unwrap();
                        st.preferred_mic_id = Some(new_id.clone());
                        st.current_mic_id = Some(new_id);
                        st.save_config();
                    }
                    self.ensure_running(
                        &mut mic_id,
                        &mut speaker_id,
                        &mut output_id,
                        &mut ref_pipe,
                        &mut mic_capture,
                        &mut processor,
                        paused,
                        paused_flag.clone(),
                    )?;
                }

                Some(EngineCommand::SetSpeakerDevice(new_id)) => {
                    if let Some(ref mut mc) = mic_capture {
                        mc.shutdown();
                    }
                    mic_capture = None;
                    processor = None;
                    if let Some(ref mut p) = ref_pipe {
                        p.shutdown();
                    }
                    ref_pipe = None;
                    speaker_id = Some(new_id.clone());
                    {
                        let mut st = self.state.lock().unwrap();
                        st.preferred_speaker_id = Some(new_id.clone());
                        st.current_speaker_id = Some(new_id);
                        st.save_config();
                    }
                    self.start_ref_pipeline(
                        &speaker_id,
                        &output_id,
                        &mut ref_pipe,
                        paused_flag.clone(),
                        "restarted (new speaker)",
                    );
                    self.ensure_running(
                        &mut mic_id,
                        &mut speaker_id,
                        &mut output_id,
                        &mut ref_pipe,
                        &mut mic_capture,
                        &mut processor,
                        paused,
                        paused_flag.clone(),
                    )?;
                }

                Some(EngineCommand::SetOutputDevice(new_id)) => {
                    let switching_mode = matches!(self.output.mode, OutputMode::Usb { .. })
                        != (new_id == usbip_mic::OUTPUT_ID);
                    let replacement = if switching_mode {
                        match RecordingOutput::start(
                            Some(new_id.clone()),
                            self.state.clone(),
                            self.verbose,
                        ) {
                            Ok(output) => Some(output),
                            Err(error) => {
                                crate::show_error_box(&format!("{error:#}"));
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    if replacement.is_some() {
                        paused = true;
                        paused_flag.store(true, Ordering::Relaxed);
                    }
                    if let Some(ref mut mc) = mic_capture {
                        mc.shutdown();
                    }
                    mic_capture = None;
                    processor = None;
                    if let Some(ref mut p) = ref_pipe {
                        p.shutdown();
                    }
                    ref_pipe = None;
                    output_id = Some(new_id.clone());
                    {
                        let mut st = self.state.lock().unwrap();
                        st.preferred_output_id = Some(new_id.clone());
                        st.current_output_id = Some(new_id);
                        st.save_config();
                    }
                    if let Some(output) = replacement {
                        self.output = output;
                    }
                    self.start_ref_pipeline(
                        &speaker_id,
                        &output_id,
                        &mut ref_pipe,
                        paused_flag.clone(),
                        "restarted (new output)",
                    );
                    self.ensure_running(
                        &mut mic_id,
                        &mut speaker_id,
                        &mut output_id,
                        &mut ref_pipe,
                        &mut mic_capture,
                        &mut processor,
                        paused,
                        paused_flag.clone(),
                    )?;
                }

                Some(EngineCommand::RefreshDevices) => {
                    crate::live::event("Devices refreshed", false);
                    if self.verbose {
                        eprintln!("[engine] Refreshing devices...");
                    }
                    if let Some(ref mut mc) = mic_capture {
                        mc.shutdown();
                    }
                    mic_capture = None;
                    processor = None;
                    if let Some(ref mut p) = ref_pipe {
                        p.shutdown();
                    }
                    ref_pipe = None;
                    let (new_mic, new_spk, new_out) = self.refresh_devices_preserving(
                        mic_id.as_deref(),
                        speaker_id.as_deref(),
                        output_id.as_deref(),
                    );
                    mic_id = new_mic;
                    speaker_id = new_spk;
                    output_id = new_out;
                    self.start_ref_pipeline(
                        &speaker_id,
                        &output_id,
                        &mut ref_pipe,
                        paused_flag.clone(),
                        "started after refresh",
                    );
                    self.ensure_running(
                        &mut mic_id,
                        &mut speaker_id,
                        &mut output_id,
                        &mut ref_pipe,
                        &mut mic_capture,
                        &mut processor,
                        paused,
                        paused_flag.clone(),
                    )?;
                }

                Some(EngineCommand::Pause) => {
                    paused = true;
                    paused_flag.store(true, Ordering::Relaxed);
                    if let Some(ref mut mc) = mic_capture {
                        mc.shutdown();
                    }
                    mic_capture = None;
                    crate::live::event("Output closed by Windows: paused, mic released", false);
                    if self.verbose {
                        eprintln!(
                            "[engine] Processing paused; microphone released, reference pipeline kept alive."
                        );
                    }
                }

                Some(EngineCommand::Resume) => {
                    paused = false;
                    self.ensure_running(
                        &mut mic_id,
                        &mut speaker_id,
                        &mut output_id,
                        &mut ref_pipe,
                        &mut mic_capture,
                        &mut processor,
                        paused,
                        paused_flag.clone(),
                    )?;
                    frames_processed = 0;
                    resync_ref = true;
                    // Stale mic audio from before the pause must not play out.
                    mic_hold.clear();
                    crate::live::event("Output opened by Windows: echo cancellation running", false);
                    if self.verbose && mic_capture.is_some() && ref_pipe.is_some() {
                        eprintln!("[engine] Resumed with persistent threads/resources.");
                    }
                }

                None => {}
            }

            let now = (aec_enabled, !paused);
            if now != published {
                let mut st = self.state.lock().unwrap();
                st.aec_enabled = now.0;
                st.mic_active = now.1;
                published = now;
            }

            // ----------------------------------------------------------------
            // Audio processing loop.
            // ----------------------------------------------------------------
            let Some(ref_pipe) = ref_pipe.as_mut() else {
                thread::sleep(Duration::from_millis(100));
                continue;
            };

            if paused {
                continue;
            }

            let out_prod = match &mut self.output.mode {
                OutputMode::Usb { producer, .. } => producer,
                OutputMode::Cable { .. } => ref_pipe.out_prod.as_mut().unwrap(),
            };

            if let Some(mc) = mic_capture.as_mut() {
                // --- All threads running: wait for a mic frame then run AEC ---
                if mc.cons.available() < FRAME_SIZE {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }

                // The reference keeps whatever was left at Pause, and loopback
                // pushes while the mic thread is still opening its device, so
                // after a Resume the reference holds more audio than the mic.
                // The loop below pops at most one ref frame per mic frame, so
                // that surplus would never drain: drop the oldest part once.
                if resync_ref {
                    let excess = ref_pipe
                        .ref_cons
                        .available()
                        .saturating_sub(mc.cons.available());
                    let dropped = ref_pipe.ref_cons.discard(excess);
                    if dropped > 0 {
                        crate::live::event(format!("Speaker sound re-synced (dropped {} ms)", dropped * 1000 / SAMPLE_RATE), false);
                    }
                    if self.verbose && dropped > 0 {
                        eprintln!("[engine] Reference realigned: dropped {} stale samples.", dropped);
                    }
                    resync_ref = false;
                }

                crate::live::queues(mc.cons.available(), ref_pipe.ref_cons.available(), out_prod.available());
                mc.cons.pop(&mut mic_frame);
                if let Some(link) = &self.link {
                    // The raw mic goes out before the hold: the partner needs
                    // it as early as possible.
                    link.send_mic(&mic_frame);
                    link.partner_frame(&mut partner_frame);
                }
                partner_max = partner_frame.iter().fold(partner_max, |m, s| m.max(s.abs()));
                let ref_available = ref_pipe.ref_cons.available().min(FRAME_SIZE);
                ref_pipe.ref_cons.pop(&mut ref_frame[..ref_available]);
                ref_frame[ref_available..].fill(0.0);
                if let Some((files, left)) = rec.as_mut().filter(|r| r.1 > 0) {
                    use std::io::Write;
                    for (f, x) in files.iter_mut().zip([&mic_frame[..], &ref_frame[..], &partner_frame[..]]) {
                        let _ = f.write_all(bytemuck_f32(x));
                    }
                    *left -= 1;
                    if *left == 0 {
                        crate::live::event("Recording done", false);
                    }
                }

                // Always processed, silent references too: the mic hold sits
                // between the two cancellers and must not be skipped.
                if mic_volume.0 != mic_id {
                    mic_volume = (mic_id.clone(), mic_id.as_deref().and_then(|id| device::MicVolume::open(id).ok()));
                }
                let level = mic_volume.1.as_ref().and_then(|m| m.get());
                if let Some(v) = level {
                    processor.as_mut().unwrap().set_mic_volume(v);
                }
                let moved = processor.as_mut().unwrap().process_frame(&mic_frame, &ref_frame, &partner_frame, &mut mic_hold, &mut out_frame);
                if moved != 0 {
                    crate::live::event(format!("Mic held {:.0} ms so the partner's voice can be removed", mic_hold.hold_ms()), false);
                }

                if aec_enabled {
                    if let (Some(next), Some(m)) = (cleanup.process(&mut out_frame, level), &mic_volume.1) {
                        m.set(next);
                    }
                }
                let sent = output_frame(aec_enabled, &mic_frame, &out_frame);
                out_prod.push(sent);
                frames_processed += 1;
                crate::live::frame(&mic_frame, sent);

                if self.verbose && last_report.elapsed().as_secs() >= 2 {
                    let mic_peak = mic_frame.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                    let out_peak = sent.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                    let partner_peak = std::mem::take(&mut partner_max);
                    println!(
                        "[diag] frames={}, mic_peak={:.4}, out_peak={:.4}, partner_peak={:.4}, jitter_ms={:.1}, hold_ms={:.1}, mic_buf={}, ref_buf={}, out_buf={}",
                        frames_processed,
                        mic_peak,
                        out_peak,
                        partner_peak,
                        self.link.as_ref().map_or(0.0, |l| l.fill_ms()),
                        mic_hold.hold_ms(),
                        mc.cons.available(),
                        ref_pipe.ref_cons.available(),
                        out_prod.available(),
                    );
                    last_report = Instant::now();
                }
            } else {
                // --- Loopback+render up but mic not yet started (edge case): feed silence ---
                let available = ref_pipe.ref_cons.available();
                if available >= FRAME_SIZE {
                    ref_pipe.ref_cons.pop(&mut ref_frame[..FRAME_SIZE]);
                }
                out_frame.fill(0.0);
                out_prod.push(&out_frame);
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::output_frame;

    #[test]
    fn output_follows_switch_when_off() {
        let mic = [0.5f32; 4];
        let processed = [0.1f32; 4];
        assert_eq!(output_frame(false, &mic, &processed), &mic);
    }

    #[test]
    fn output_is_processed_when_on() {
        let mic = [0.5f32; 4];
        let processed = [0.1f32; 4];
        assert_eq!(output_frame(true, &mic, &processed), &processed);
    }
}

fn bytemuck_f32(x: &[f32]) -> &[u8] {
    // SAFETY: f32 has no padding; any byte view of it is valid.
    unsafe { std::slice::from_raw_parts(x.as_ptr().cast(), std::mem::size_of_val(x)) }
}
