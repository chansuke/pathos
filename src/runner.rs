//! Silon [`AppEffectRunner`] for [`PathosWindow`]: bridges pure window state
//! transitions to audio output, file dialogs and disk IO, the agent Unix
//! socket (ADR 35), and plugin host processes (ADR 41).

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{AnyWindowHandle, App, PathPromptOptions, PromptLevel};
use pathos_agent::{Call, Listener};
use pathos_core::Edit;
use pathos_playback::live::Format;
use pathos_playback::output::Output;
use pathos_plugins::HostProgram;
use pathos_plugins::find::PluginSearch;
use pathos_plugins::jobs::{Job, JobNews};
use pathos_plugins::live::LiveNews;
use pathos_window::meter::Meter;
use pathos_window::view_model::{AudioSnapshot, RuntimeSync};
use pathos_window::{CloseChoice, PathosWindow, WindowAction, WindowEffect, WindowSubscription};
use silon_core::{BoxFuture, BoxStream};
use silon_gpui::AppEffectRunner;

use crate::controller::Controller;

/// How long a save waits for the live plugins to keep their changes.
const LIVE_SAVE: Duration = Duration::from_secs(12);

/// How often a save checks whether the live plugins have answered.
const CHECK_SAVE: Duration = Duration::from_millis(50);

/// Animation tick period (~60 fps) while playback, meter decay, or live status
/// is active.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

enum JobEvent {
    News(JobNews),
    Ended(u64),
}

struct Runtime {
    controller: Controller,
    output: Result<Output, String>,
    meter: Meter,
    metered: Option<Instant>,
    host: Result<HostProgram, String>,
    opened: Instant,
    socket_path: PathBuf,
    live_tx: mpsc::UnboundedSender<LiveNews>,
    live_rx: Option<mpsc::UnboundedReceiver<LiveNews>>,
    job_tx: mpsc::UnboundedSender<JobEvent>,
    job_rx: Option<mpsc::UnboundedReceiver<JobEvent>>,
    pending_calls: Arc<Mutex<HashMap<u64, Call>>>,
    next_call_id: Arc<AtomicU64>,
    live_inbox: Arc<Mutex<VecDeque<LiveNews>>>,
    job_inbox: Arc<Mutex<VecDeque<JobNews>>>,
    window: Rc<RefCell<Option<AnyWindowHandle>>>,
}

impl Runtime {
    fn now(&self) -> Duration {
        clock().saturating_duration_since(self.opened)
    }

    fn live_format(&self) -> Result<Format, String> {
        match &self.output {
            Ok(output) => output.live_format().map_err(|error| error.to_string()),
            Err(error) => Err(format!("there is no audio output: {error}")),
        }
    }

    fn audio_snapshot(&self) -> AudioSnapshot {
        match &self.output {
            Ok(output) => {
                let transport = output.transport();
                AudioSnapshot {
                    error: None,
                    sample_rate: Some(output.sample_rate().get()),
                    playing: transport.is_playing(),
                    frame: transport.position(),
                }
            }
            Err(error) => AudioSnapshot {
                error: Some(error.clone()),
                sample_rate: None,
                playing: false,
                frame: 0,
            },
        }
    }

    fn publish(&mut self) {
        if let Ok(output) = &self.output {
            match self.controller.snapshot(output.sample_rate()) {
                Some(snapshot) => output.publish(snapshot),
                None => output.transport().stop(),
            }
        }
        self.launch();
    }

    fn reset_transport_and_publish(&mut self) {
        if let Ok(output) = &self.output {
            output.transport().stop();
            output.transport().seek(0);
        }
        self.publish();
    }

    fn changed(&mut self, changed: bool) {
        if changed {
            self.publish();
        } else {
            self.launch();
        }
    }

    fn launch(&mut self) {
        loop {
            let starts = self.controller.take_live_starts();
            if starts.is_empty() {
                return;
            }
            for start in starts {
                let (track, run) = (start.track, start.run);
                let sender = self.live_tx.clone();
                let say = move |news| {
                    let _ = sender.unbounded_send(news);
                };
                let thread = match &self.host {
                    Ok(program) => start.spawn(program.clone(), say),
                    Err(reason) => Err(io::Error::other(reason.clone())),
                };
                let now = self.now();
                self.controller.live_spawned(track, run, thread, now);
            }
        }
    }

    fn start_job(&mut self, job: Option<Job>) {
        let Some(job) = job else {
            return;
        };
        struct NotifyOnDrop {
            number: u64,
            sender: mpsc::UnboundedSender<JobEvent>,
        }
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                let _ = self.sender.unbounded_send(JobEvent::Ended(self.number));
            }
        }
        let number = job.number();
        let guard = NotifyOnDrop {
            number,
            sender: self.job_tx.clone(),
        };
        let started = job.start(move |news| {
            let _ = guard.sender.unbounded_send(JobEvent::News(news));
        });
        if let Err(error) = started {
            self.controller.job_ended(number, Some(error));
        }
    }

    fn sync(&mut self) -> RuntimeSync {
        let format = self.live_format();
        let proposal = self.controller.proposal_view();
        RuntimeSync {
            applied_edits: Vec::new(),
            preserve_view: false,
            replaced_document: None,
            saved: Some(self.controller.saved.state()),
            notice: Some(self.controller.notice.clone()),
            unplayable: self.controller.unplayable().map(str::to_owned),
            clear_looping: false,
            clear_panel: false,
            proposal,
            plugins: self.controller.plugins_snapshot(&format),
            audio: self.audio_snapshot(),
            saving_live: self.controller.saving_live(),
            save_completed: false,
            save_failed: false,
        }
    }
}

/// Runs side effects and opens subscriptions for [`PathosWindow`].
pub struct PathosRunner {
    runtime: Rc<RefCell<Runtime>>,
}

impl PathosRunner {
    pub fn new(
        output: Result<Output, String>,
        search: Result<PluginSearch, String>,
        socket_path: PathBuf,
        window: Rc<RefCell<Option<AnyWindowHandle>>>,
    ) -> Self {
        let host = search
            .as_ref()
            .map(|s| s.program.clone())
            .map_err(Clone::clone);
        let mut controller = Controller::default();
        controller.search_plugins_with(search);
        let (live_tx, live_rx) = mpsc::unbounded();
        let (job_tx, job_rx) = mpsc::unbounded();
        Self {
            runtime: Rc::new(RefCell::new(Runtime {
                controller,
                output,
                meter: Meter::default(),
                metered: None,
                host,
                opened: clock(),
                socket_path,
                live_tx,
                live_rx: Some(live_rx),
                job_tx,
                job_rx: Some(job_rx),
                pending_calls: Arc::new(Mutex::new(HashMap::new())),
                next_call_id: Arc::new(AtomicU64::new(1)),
                live_inbox: Arc::new(Mutex::new(VecDeque::new())),
                job_inbox: Arc::new(Mutex::new(VecDeque::new())),
                window,
            })),
        }
    }
}

impl AppEffectRunner<PathosWindow> for PathosRunner {
    fn run(&self, effect: WindowEffect, cx: &mut App) -> BoxFuture<'static, Option<WindowAction>> {
        match effect {
            WindowEffect::ProjectEdited { edit } => {
                let mut rt = self.runtime.borrow_mut();
                if let Ok(parsed) = edit.parse::<Edit>() {
                    let changed = rt.controller.apply_window_edit(parsed);
                    rt.changed(changed);
                }
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::PreviewAudio { command } => {
                let mut rt = self.runtime.borrow_mut();
                let parsed = command.and_then(|line| match line.parse::<Edit>().ok()? {
                    Edit::Apply(cmd) => Some(cmd),
                    _ => None,
                });
                let was_unplayable = rt.controller.unplayable().is_some();
                rt.controller.set_window_pending(parsed);
                rt.publish();
                if rt.controller.unplayable().is_some() != was_unplayable {
                    let sync = rt.sync();
                    ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
                } else {
                    ready(None)
                }
            }
            WindowEffect::SetPlaybackOptions { looping, metronome } => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller
                    .sync_window_playback_options(looping.map(|(a, b)| a..b), metronome);
                rt.publish();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::SyncPanel { panel } => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.sync_window_panel(panel);
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::PlayOrStop => {
                let mut rt = self.runtime.borrow_mut();
                if !rt.controller.playable() {
                    rt.publish();
                }
                if rt.controller.playable()
                    && let Ok(output) = &rt.output
                {
                    let transport = output.transport();
                    if transport.is_playing() {
                        transport.stop();
                    } else {
                        transport.play();
                    }
                }
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::Rewind => {
                let mut rt = self.runtime.borrow_mut();
                if let Ok(output) = &rt.output {
                    output.transport().seek(0);
                }
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::PromptSavePath { suggested_name } => {
                let dir = self.runtime.borrow().controller.saved.directory();
                let prompt = cx.prompt_for_new_path(&dir, Some(&suggested_name));
                Box::pin(async move {
                    match prompt.await {
                        Ok(Ok(path)) => Some(WindowAction::SavePathChosen(path)),
                        Ok(Err(error)) => Some(WindowAction::SavePromptFailed(error.to_string())),
                        Err(_) => Some(WindowAction::SavePathChosen(None)),
                    }
                })
            }
            WindowEffect::SaveTo(path) => {
                let mut rt = self.runtime.borrow_mut();
                if rt.controller.saving_live() {
                    let sync = rt.sync();
                    return ready(Some(WindowAction::RuntimeSynced(Box::new(sync))));
                }
                let saved = rt.controller.save_to(path);
                let mut sync = rt.sync();
                sync.save_completed = saved
                    && !rt.controller.saving_live()
                    && !rt.controller.needs_close_confirmation();
                sync.save_failed = !saved || (!sync.saving_live && !sync.save_completed);
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::CheckSaveWait => {
                let mut rt = self.runtime.borrow_mut();
                if rt.controller.saving_live() {
                    ready(None)
                } else {
                    let mut sync = rt.sync();
                    sync.save_completed = !rt.controller.needs_close_confirmation();
                    sync.save_failed = !sync.save_completed;
                    ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
                }
            }
            WindowEffect::FinishSave => {
                let mut rt = self.runtime.borrow_mut();
                let before = rt.controller.editor.document().edits().len();
                let saved = rt.controller.finish_save();
                let mut sync = rt.sync();
                sync.applied_edits = rt.controller.edits_since(before);
                sync.save_completed = saved;
                sync.save_failed = !saved;
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::PromptOpenPath => {
                let prompt = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: None,
                });
                Box::pin(async move {
                    match prompt.await {
                        Ok(Ok(Some(paths))) => {
                            Some(WindowAction::OpenPathChosen(paths.into_iter().next()))
                        }
                        Ok(Ok(None)) | Err(_) => Some(WindowAction::OpenPathChosen(None)),
                        Ok(Err(error)) => Some(WindowAction::OpenPromptFailed(error.to_string())),
                    }
                })
            }
            WindowEffect::OpenPath(path) => {
                let mut rt = self.runtime.borrow_mut();
                let opened = rt.controller.can_open() && rt.controller.open_path(path);
                if opened {
                    rt.reset_transport_and_publish();
                }
                let mut sync = rt.sync();
                if opened {
                    sync.replaced_document = Some(rt.controller.editor.document().save());
                    sync.clear_looping = true;
                    sync.clear_panel = true;
                }
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::OpenCliPath(path) => {
                let mut rt = self.runtime.borrow_mut();
                let opened = rt.controller.can_open() && rt.controller.open_cli_path(path);
                if opened {
                    rt.reset_transport_and_publish();
                }
                let mut sync = rt.sync();
                if opened {
                    sync.replaced_document = Some(rt.controller.editor.document().save());
                    sync.clear_looping = true;
                    sync.clear_panel = true;
                }
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::PromptClose { name } => {
                let handle = *self.runtime.borrow().window.borrow();
                let Some(handle) = handle else {
                    return ready(Some(WindowAction::CloseChoice(CloseChoice::Cancel)));
                };
                let prompt = handle.update(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Warning,
                        &format!("Save the changes to {name}?"),
                        Some("Unsaved changes will be lost."),
                        &["Save", "Close Without Saving", "Cancel"],
                        cx,
                    )
                });
                match prompt {
                    Ok(answer) => Box::pin(async move {
                        let choice = match answer.await {
                            Ok(0) => CloseChoice::Save,
                            Ok(1) => CloseChoice::Discard,
                            _ => CloseChoice::Cancel,
                        };
                        Some(WindowAction::CloseChoice(choice))
                    }),
                    Err(_) => ready(Some(WindowAction::CloseChoice(CloseChoice::Cancel))),
                }
            }
            effect @ (WindowEffect::CloseWindow | WindowEffect::DiscardAndClose) => {
                if matches!(effect, WindowEffect::CloseWindow) {
                    let mut rt = self.runtime.borrow_mut();
                    if rt.controller.needs_close_confirmation() || rt.controller.saving_live() {
                        let sync = rt.sync();
                        return ready(Some(WindowAction::RuntimeSynced(Box::new(sync))));
                    }
                }
                let handle = *self.runtime.borrow().window.borrow();
                if let Some(handle) = handle {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
                ready(None)
            }
            WindowEffect::ApplyProposal => {
                let mut rt = self.runtime.borrow_mut();
                let before = rt.controller.editor.document().edits().len();
                let changed = rt.controller.apply_proposal();
                if changed {
                    rt.publish();
                }
                let mut sync = rt.sync();
                sync.applied_edits = rt.controller.edits_since(before);
                sync.preserve_view = true;
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::DismissProposal => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.dismiss_proposal();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::AnswerAgentCall { id } => {
                let mut rt = self.runtime.borrow_mut();
                let call = rt
                    .pending_calls
                    .lock()
                    .ok()
                    .and_then(|mut map| map.remove(&id));
                if let Some(call) = call {
                    let response = rt.controller.handle_request(call.request.clone());
                    call.reply(response);
                }
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::ScanPlugins => {
                let mut rt = self.runtime.borrow_mut();
                let job = rt.controller.scan_plugins();
                rt.start_job(job);
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::CancelJob => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.cancel_job();
                rt.launch();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::Freeze => {
                let mut rt = self.runtime.borrow_mut();
                let rate = rt.output.as_ref().ok().map(Output::sample_rate);
                let job = rt.controller.freeze(rate);
                rt.start_job(job);
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::UseProjectSettings => {
                let mut rt = self.runtime.borrow_mut();
                let rate = rt.output.as_ref().ok().map(Output::sample_rate);
                let job = rt.controller.use_project_settings(rate);
                rt.start_job(job);
                rt.publish();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::LoadPlugin => {
                let mut rt = self.runtime.borrow_mut();
                let format = rt.live_format();
                let job = rt.controller.load(format);
                rt.start_job(job);
                rt.launch();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::LoadAllPlugins => {
                let mut rt = self.runtime.borrow_mut();
                let format = rt.live_format();
                let job = rt.controller.load_all(format);
                rt.start_job(job);
                rt.launch();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::UnloadPlugin => {
                let mut rt = self.runtime.borrow_mut();
                let changed = rt.controller.unload();
                rt.changed(changed);
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::KeepSettings => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.keep_settings();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::OpenPluginWindow => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.open_plugin_window();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::ClosePluginWindow => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.close_plugin_window();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::PreviewPluginParameter { track, id, value } => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.preview_parameter(track, id, value);
                rt.launch();
                ready(None)
            }
            WindowEffect::EndSlide { track, id, value } => {
                let mut rt = self.runtime.borrow_mut();
                let before = rt.controller.editor.document().edits().len();
                let changed = rt.controller.commit_parameter(track, id, value);
                rt.changed(changed);
                let mut sync = rt.sync();
                sync.applied_edits = rt.controller.edits_since(before);
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::CancelSlide { track } => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.cancel_parameter_slide(track);
                rt.launch();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::DrainLiveNews => {
                let mut rt = self.runtime.borrow_mut();
                let was_saving = rt.controller.saving_live();
                let before = rt.controller.editor.document().edits().len();
                let drained: Vec<_> = rt
                    .live_inbox
                    .lock()
                    .map(|mut q| q.drain(..).collect())
                    .unwrap_or_default();
                let mut any_changed = false;
                for news in drained {
                    let now = rt.now();
                    if rt.controller.hear_live(news, now) {
                        any_changed = true;
                    }
                    let job = rt.controller.take_job();
                    rt.start_job(job);
                }
                rt.changed(any_changed);
                let mut sync = rt.sync();
                sync.applied_edits = rt.controller.edits_since(before);
                if was_saving && !rt.controller.saving_live() {
                    sync.save_completed = !rt.controller.needs_close_confirmation();
                    sync.save_failed = !sync.save_completed;
                }
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::DrainJobNews => {
                let mut rt = self.runtime.borrow_mut();
                let before = rt.controller.editor.document().edits().len();
                let drained: Vec<_> = rt
                    .job_inbox
                    .lock()
                    .map(|mut q| q.drain(..).collect())
                    .unwrap_or_default();
                let mut any_changed = false;
                for news in drained {
                    if rt.controller.hear(news) {
                        any_changed = true;
                    }
                }
                rt.changed(any_changed);
                let mut sync = rt.sync();
                sync.applied_edits = rt.controller.edits_since(before);
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::FinishJob { number } => {
                let mut rt = self.runtime.borrow_mut();
                rt.controller.job_ended(number, None);
                rt.launch();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::PollLive => {
                let mut rt = self.runtime.borrow_mut();
                let now = rt.now();
                rt.controller.poll_live(now);
                rt.launch();
                let sync = rt.sync();
                ready(Some(WindowAction::RuntimeSynced(Box::new(sync))))
            }
            WindowEffect::PollFrame => {
                let mut rt = self.runtime.borrow_mut();
                let now = rt.now();
                rt.controller.watch_live(now);
                let polled = if let Ok(output) = &rt.output {
                    output.collect();
                    let transport = output.transport();
                    Some((
                        transport.take_peaks(),
                        transport.position(),
                        transport.is_playing(),
                    ))
                } else {
                    None
                };
                let (frame, playing) = if let Some((peaks, frame, playing)) = polled {
                    let instant = clock();
                    let elapsed = rt.metered.map_or(Duration::ZERO, |then| instant - then);
                    rt.metered = Some(instant);
                    rt.meter.update(peaks, elapsed);
                    (frame, playing)
                } else {
                    (0, false)
                };
                let meter = rt.meter;
                let live_animating = rt.controller.live_changes();
                ready(Some(WindowAction::FrameSynced {
                    frame,
                    playing,
                    meter,
                    live_animating,
                }))
            }
        }
    }

    fn subscribe(&self, subscription: WindowSubscription) -> BoxStream<'static, WindowAction> {
        match subscription {
            WindowSubscription::AgentSocket => {
                let rt = self.runtime.borrow();
                let socket = rt.socket_path.clone();
                let pending = Arc::clone(&rt.pending_calls);
                let next_id = Arc::clone(&rt.next_call_id);
                match Listener::bind(&socket) {
                    Ok(listener) => {
                        Box::pin(futures::stream::unfold(listener, move |mut listener| {
                            let pending = Arc::clone(&pending);
                            let next_id = Arc::clone(&next_id);
                            async move {
                                let call = listener.next().await?;
                                let id = next_id.fetch_add(1, Ordering::Relaxed);
                                if let Ok(mut map) = pending.lock() {
                                    map.insert(id, call);
                                }
                                Some((WindowAction::AgentCallArrived { id }, listener))
                            }
                        }))
                    }
                    Err(error) => {
                        eprintln!("agents cannot connect at {}: {error}", socket.display());
                        Box::pin(futures::stream::empty())
                    }
                }
            }
            WindowSubscription::LivePlugins => {
                let mut rt = self.runtime.borrow_mut();
                let inbox = Arc::clone(&rt.live_inbox);
                let Some(rx) = rt.live_rx.take() else {
                    return Box::pin(futures::stream::empty());
                };
                Box::pin(rx.map(move |news| {
                    if let Ok(mut queue) = inbox.lock() {
                        queue.push_back(news);
                    }
                    WindowAction::LiveNewsArrived
                }))
            }
            WindowSubscription::PluginJobs => {
                let mut rt = self.runtime.borrow_mut();
                let inbox = Arc::clone(&rt.job_inbox);
                let Some(rx) = rt.job_rx.take() else {
                    return Box::pin(futures::stream::empty());
                };
                Box::pin(rx.map(move |event| match event {
                    JobEvent::News(news) => {
                        if let Ok(mut queue) = inbox.lock() {
                            queue.push_back(news);
                        }
                        WindowAction::JobNewsArrived
                    }
                    JobEvent::Ended(number) => WindowAction::JobThreadEnded { number },
                }))
            }
            WindowSubscription::AnimationFrame => {
                Box::pin(smol::Timer::interval(FRAME_INTERVAL).map(|_| WindowAction::FrameTick))
            }
            WindowSubscription::LivePoll { at_ms } => {
                let now = self.runtime.borrow().now();
                let wait = Duration::from_millis(at_ms).saturating_sub(now);
                Box::pin(futures::stream::once(async move {
                    smol::Timer::after(wait).await;
                    WindowAction::LivePollDue
                }))
            }
            WindowSubscription::SaveWait { generation } => {
                let ticks = (LIVE_SAVE.as_millis() / CHECK_SAVE.as_millis()) as usize;
                let stream = futures::stream::unfold(0_usize, move |step| async move {
                    if step >= ticks {
                        return None;
                    }
                    smol::Timer::after(CHECK_SAVE).await;
                    let next = step + 1;
                    let action = if next >= ticks {
                        WindowAction::SaveWaitTimeoutFor { generation }
                    } else {
                        WindowAction::SaveWaitTickFor { generation }
                    };
                    Some((action, next))
                });
                Box::pin(stream)
            }
        }
    }
}

fn ready(action: Option<WindowAction>) -> BoxFuture<'static, Option<WindowAction>> {
    Box::pin(async move { action })
}

/// The time of a frame or live-plugin event. Only the runner reads the clock
/// and passes elapsed time to the pure meter and live session (clippy.toml).
#[expect(
    clippy::disallowed_methods,
    reason = "the runner reads the monotonic clock and passes elapsed time in"
)]
fn clock() -> Instant {
    Instant::now()
}
