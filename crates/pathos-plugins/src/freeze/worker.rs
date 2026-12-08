//! The work of a freeze: it waits for the host and for the disk, and ends
//! with a [`FrozenTrack`] or an error, never with a part of the sound.

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pathos_assets::{Asset, AssetFolder, Channels, PluginState};
use pathos_core::{AssetRef, Edit, EditError, Parameter, PluginIdentifier, Reference};
use pathos_folder::{load_audio, load_state};
use pathos_plugin_ipc::app::{Host, HostError, HostProgram, OfflineError, Status};
use pathos_plugin_ipc::block::Frame;
use pathos_plugin_ipc::message::MAX_ITEMS;
use pathos_plugin_ipc::wait::{Cancel, Deadline};
use pathos_render::{Audio, at_rate};

use super::plan::{End, FreezeEnd, Plan};
use super::{FREEZE_RATE, FreezeError, FreezeRequest, FrozenTrack, PluginFailure, Step};
use crate::find::{Catalog, PluginSearch, SCAN_LIMIT, scan};

/// The most bytes of samples that may be in memory to convert a freeze.
const MAX_CONVERSION: u64 = 1_000_000_000;

/// How long a host may take to end once it has given all of the sound, and
/// to say how it ended after it has closed its channel.
const END: Duration = Duration::from_secs(5);

/// How long the parts of a freeze may take or be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreezeLimits {
    /// The most frames of a block.
    pub block: usize,
    /// For the host to start, and then for each request before the first
    /// block.
    pub request: Duration,
    /// For each block. There is no limit for all of them together, since a
    /// plugin can be slow and the user can cancel.
    pub render_block: Duration,
    /// How long the plugin has to be quiet at the end.
    pub quiet: Duration,
    /// How long the sound can go on after the last note.
    pub tail: Duration,
    /// How long the sound can be.
    pub total: Duration,
    /// The latency that the plugin can have.
    pub latency: Duration,
}

impl Default for FreezeLimits {
    fn default() -> Self {
        Self {
            block: 512,
            request: Duration::from_secs(120),
            render_block: Duration::from_secs(60),
            quiet: Duration::from_secs(5),
            tail: Duration::from_secs(30),
            total: Duration::from_secs(600),
            latency: Duration::from_secs(10),
        }
    }
}

/// What a freeze is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreezeProgress {
    /// It lists the installed plugins.
    Scanning,
    /// It starts the host and prepares the plugin.
    Loading,
    /// It has rendered this part of the longest possible sound in percent,
    /// which is at most 99. It can end earlier, once the plugin is quiet.
    Rendering(u8),
    /// It stores the sound.
    Saving,
    /// It checks what it has stored, and converts it for playback.
    Checking,
}

/// What a freeze gives back.
#[derive(Debug)]
pub struct FreezeDone {
    /// The catalog that it used. It can be new even if the freeze failed.
    pub catalog: Option<Arc<Catalog>>,
    pub result: Result<FrozenTrack, FreezeError>,
}

/// Freezes the track of `request` in a new host. It takes the plugin from
/// `catalog`, and scans once if that does not have it or its file is gone.
/// `progress` is called at most once for each percent. All waits for a host
/// end with `cancel`. A step on the disk ends first, and then the freeze is
/// cancelled too.
///
/// The asset is stored and then checked in its folder. Nothing else of the
/// project changes. After an error, an asset that was stored stays, and
/// nothing refers to it.
pub fn freeze(
    request: FreezeRequest,
    search: &PluginSearch,
    mut catalog: Option<Arc<Catalog>>,
    limits: &FreezeLimits,
    cancel: &Cancel,
    progress: impl FnMut(FreezeProgress),
) -> FreezeDone {
    let mut work = Work {
        search,
        limits,
        cancel,
        progress,
    };
    let result = work.freeze(request, &mut catalog);
    FreezeDone { catalog, result }
}

/// A plugin in its file, and what it gets before it is activated.
pub(crate) struct Voice {
    pub(crate) file: PathBuf,
    pub(crate) identifier: PluginIdentifier,
    pub(crate) state: Option<PluginState>,
    pub(crate) parameters: Vec<(u32, f64)>,
}

impl Voice {
    /// Starts a new host, which loads the plugin, then its state and then
    /// every value, while the plugin is inactive. Each request has `limit`.
    /// The caller activates it in its own mode. A file that is gone is not
    /// looked for again, since another copy could sound different.
    pub(crate) fn prepare(
        &self,
        program: &HostProgram,
        cancel: &Cancel,
        limit: Duration,
    ) -> Result<Host, FreezeError> {
        if !self.file.exists() {
            return Err(self.failed(Step::Load, PluginFailure::Gone));
        }
        let request = || Deadline::after(limit);
        let mut host = start(program, cancel, request())?;
        host.load(&self.file, &self.identifier.to_string(), request())
            .map_err(self.refused(Step::Load))?;
        if let Some(state) = &self.state {
            host.load_state(state.bytes().to_vec(), request())
                .map_err(self.refused(Step::State))?;
        }
        // A plugin without parameters refuses even none of them.
        if !self.parameters.is_empty() {
            host.set_parameters(&self.parameters, request())
                .map_err(self.refused(Step::Parameters))?;
        }
        Ok(host)
    }

    fn failed(&self, step: Step, failure: PluginFailure) -> FreezeError {
        FreezeError::Plugin {
            identifier: self.identifier.to_string(),
            file: self.file.clone(),
            step,
            failure,
        }
    }

    /// The error of a request in `step`.
    pub(crate) fn refused(&self, step: Step) -> impl FnOnce(HostError) -> FreezeError {
        move |error| match error {
            HostError::Ended(Status::Cancelled) => FreezeError::Cancelled,
            error => self.failed(step, PluginFailure::Host(error)),
        }
    }
}

/// What every step of a freeze needs.
struct Work<'a, P> {
    search: &'a PluginSearch,
    limits: &'a FreezeLimits,
    cancel: &'a Cancel,
    progress: P,
}

impl<P: FnMut(FreezeProgress)> Work<'_, P> {
    /// Whatever can fail without a plugin fails before one runs.
    fn freeze(
        &mut self,
        request: FreezeRequest,
        catalog: &mut Option<Arc<Catalog>>,
    ) -> Result<FrozenTrack, FreezeError> {
        let played = &request.played;
        let folder = &request.folder;
        self.go_on()?;
        let parameters = parameters(played.parameters())?;
        let total = self.limits.total;
        let plan = Plan::new(&request.project, request.track, frames(total))
            .map_err(|error| FreezeError::of_plan(error, total))?;
        let load = |state| load_state(Some(folder), state);
        let state = played.state().map(load).transpose()?;
        let voice = Voice {
            file: self.find(&request, catalog)?,
            identifier: *played.identifier(),
            state,
            parameters,
        };

        let (samples, end) = self.render(&voice, &plan)?;
        self.start(FreezeProgress::Saving)?;
        let asset = Asset::new(FREEZE_RATE, Channels::Stereo, samples)?;
        self.go_on()?;
        folder.store(&asset).map_err(|error| FreezeError::Store {
            folder: folder.path().to_owned(),
            error,
        })?;
        let command = pathos_folder::freeze(request.track, &asset);
        // The check reads it again, and there is no need for two of them.
        drop(asset);

        self.start(FreezeProgress::Checking)?;
        let reference = Edit::Apply(command).reference();
        let Some(Reference::Asset(asset)) = reference else {
            return Err(FreezeError::Edit(EditError::InvalidAsset));
        };
        pathos_folder::check(Some(folder), &[Reference::Asset(asset)])?;
        self.go_on()?;
        let prepare = |rate| prepare(folder, &asset, rate);
        let playback = request.playback_rate.map(prepare).transpose()?;
        self.go_on()?;
        Ok(request.finished(asset.hash, command, playback, end))
    }

    /// Fails once the freeze was cancelled.
    fn go_on(&self) -> Result<(), FreezeError> {
        match self.cancel.is_cancelled() {
            Ok(false) => Ok(()),
            Ok(true) => Err(FreezeError::Cancelled),
            Err(error) => Err(FreezeError::Io(error)),
        }
    }

    fn start(&mut self, step: FreezeProgress) -> Result<(), FreezeError> {
        (self.progress)(step);
        self.go_on()
    }

    /// The file of the plugin. A plugin that crashed or failed before is
    /// still the first one, and no other copy takes its place.
    fn find(
        &mut self,
        request: &FreezeRequest,
        catalog: &mut Option<Arc<Catalog>>,
    ) -> Result<PathBuf, FreezeError> {
        let (format, identifier) = (request.played.format(), request.played.identifier());
        let file = |catalog: &Catalog| {
            let found = catalog.find(format, identifier);
            let file = found.map(|plugin| plugin.file.clone());
            file.filter(|file| file.exists())
        };
        if let Some(file) = catalog.as_deref().and_then(file) {
            return Ok(file);
        }
        self.start(FreezeProgress::Scanning)?;
        let found = catalog.insert(Arc::new(scan(self.search, SCAN_LIMIT, self.cancel)?));
        file(found).ok_or_else(|| FreezeError::NotFound {
            format,
            identifier: identifier.to_string(),
            folders: self.search.folders.clone(),
            problems: found.problems.clone(),
        })
    }

    /// Plays `plan` with the plugin of `voice`, from frame 0 to its end. Each
    /// frame is the left and then the right sample.
    fn render(&mut self, voice: &Voice, plan: &Plan) -> Result<(Vec<f32>, FreezeEnd), FreezeError> {
        self.start(FreezeProgress::Loading)?;
        let limits = self.limits;
        let request = || Deadline::after(limits.request);
        let mut host = voice.prepare(&self.search.program, self.cancel, limits.request)?;
        let block = u32::try_from(limits.block).unwrap_or(u32::MAX);
        let (mut offline, latency) = host
            .offline(FREEZE_RATE.get(), block, request())
            .map_err(voice.refused(Step::Activate))?;
        let latency = u64::from(latency);
        if latency > frames(limits.latency) {
            let latency = PluginFailure::Latency {
                seconds: latency as f64 / f64::from(FREEZE_RATE.get()),
                most: limits.latency,
            };
            return Err(voice.failed(Step::Activate, latency));
        }

        let mut end = End::new(
            plan.last_off(),
            frames(limits.quiet),
            frames(limits.tail),
            frames(limits.total),
        );
        // All of it at once, so that it is never copied to make it larger.
        let mut samples = Samples::new(end.most())?;
        let mut sound = vec![[0.0; 2]; limits.block];
        let mut percent = None;
        let at_most = latency.saturating_add(end.most());
        let mut done = 0;
        loop {
            // This grows with the sound, up to `at_most`.
            let all = latency.saturating_add(end.frames());
            if done >= all {
                break;
            }
            // A block that is ready at once is taken without a wait.
            self.go_on()?;
            let now = u8::try_from(done * 100 / at_most).unwrap_or(u8::MAX);
            if percent != Some(now) {
                percent = Some(now);
                (self.progress)(FreezeProgress::Rendering(now));
            }
            // The events and the song are at their own frames. The sound
            // comes later by the latency, and what is before it is dropped.
            let block = plan.block(done, all, limits.block);
            let sound = &mut sound[..(block.frames.end - done) as usize];
            let deadline = Deadline::after(limits.render_block);
            let rendered =
                offline.render(&block.events, block.transport, sound, deadline, self.cancel);
            if let Err(error) = rendered {
                return Err(stopped(voice, &mut host, done, error));
            }
            let dropped = latency.saturating_sub(done).min(sound.len() as u64);
            let heard = &sound[dropped as usize..];
            end.hear(samples.frames(), heard);
            samples.add(heard);
            done = block.frames.end;
        }
        // All of the sound is there and was checked, however the host ends.
        host.shut_down(Deadline::after(END));
        let (kept, how) = end.result();
        Ok((samples.first(kept), how))
    }
}

/// Samples that were allocated for all frames that can come.
struct Samples(Vec<f32>);

impl Samples {
    fn new(frames: u64) -> Result<Self, FreezeError> {
        let mut samples = Vec::new();
        let count = usize::try_from(frames.saturating_mul(2)).unwrap_or(usize::MAX);
        samples
            .try_reserve_exact(count)
            .map_err(|_| FreezeError::Memory)?;
        Ok(Self(samples))
    }

    fn frames(&self) -> u64 {
        self.0.len() as u64 / 2
    }

    fn add(&mut self, frames: &[Frame]) {
        self.0.extend_from_slice(frames.as_flattened());
    }

    fn first(mut self, frames: u64) -> Vec<f32> {
        let count = usize::try_from(frames.saturating_mul(2));
        self.0.truncate(count.unwrap_or(usize::MAX));
        self.0
    }
}

fn start(program: &HostProgram, cancel: &Cancel, deadline: Deadline) -> Result<Host, FreezeError> {
    let started = Host::start_cancellable(program.clone(), cancel.clone(), deadline);
    started.map_err(|error| match error {
        HostError::Ended(Status::Cancelled) => FreezeError::Cancelled,
        error => FreezeError::Host {
            program: program.path().to_owned(),
            error,
        },
    })
}

/// Why there is no block from `frame` on. A host that has closed its pipe may
/// not have exited yet, so it is asked something that it cannot answer.
fn stopped(voice: &Voice, host: &mut Host, frame: u64, error: OfflineError) -> FreezeError {
    let step = Step::Render { frame };
    let ended = match error {
        OfflineError::Cancelled => return FreezeError::Cancelled,
        OfflineError::Ended => host.latency(Deadline::after(END)).err(),
        _ => None,
    };
    match ended {
        Some(ended) => voice.refused(step)(ended),
        None => voice.failed(step, PluginFailure::Block(error)),
    }
}

/// The values of the parameters, whose bits are those of any float.
pub(crate) fn parameters(stored: &[Parameter]) -> Result<Vec<(u32, f64)>, FreezeError> {
    if stored.len() > MAX_ITEMS {
        return Err(FreezeError::TooManyParameters(stored.len()));
    }
    let value = |parameter: &Parameter| {
        let (id, value) = (parameter.id, f64::from_bits(parameter.value));
        let finite = value.is_finite().then_some((id, value));
        finite.ok_or(FreezeError::Parameter { id, value })
    };
    stored.iter().map(value).collect()
}

fn frames(time: Duration) -> u64 {
    let rate = u128::from(FREEZE_RATE.get());
    let frames = time.as_nanos().saturating_mul(rate) / 1_000_000_000;
    u64::try_from(frames).unwrap_or(u64::MAX)
}

/// The stored audio at `rate`, so that nothing is converted when the window
/// plays it.
fn prepare(
    folder: &AssetFolder,
    asset: &AssetRef,
    rate: NonZeroU32,
) -> Result<Arc<Audio>, FreezeError> {
    if conversion(asset.frames, rate) > MAX_CONVERSION {
        return Err(FreezeError::TooLargeToPlay(rate));
    }
    let audio = load_audio(Some(folder), asset)?;
    Ok(at_rate(asset, audio, rate)?)
}

/// The bytes of samples before and after a conversion of that many frames to
/// `rate`, or 0 if none is needed.
fn conversion(frames: u32, rate: NonZeroU32) -> u64 {
    let of_frames = |frames: u64| frames * size_of::<Frame>() as u64;
    let frames = u64::from(frames);
    let converted = frames * u64::from(rate.get());
    if rate == FREEZE_RATE {
        0
    } else {
        of_frames(frames) + of_frames(converted.div_ceil(FREEZE_RATE.get().into()))
    }
}

#[cfg(test)]
mod tests;
