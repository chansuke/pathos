/-!
# Project model

The project is a value, and `step` is the only way to change it (ADR 2). This
file is the specification of the Rust core in `crates/pathos-core` (ADR 3).
-/

namespace Pathos

/-- Musical time in ticks. -/
abbrev Tick := Nat

/-- Ticks per quarter note. -/
def ppq : Nat := 960

/-- No clip or tempo change may lie beyond this tick. -/
def maxTick : Tick := 2 ^ 40

/-- Slowest accepted tempo, in microseconds per quarter note (1 BPM). -/
def maxUsPerQuarter : Nat := 60000000

/-- The highest MIDI pitch. -/
def maxPitch : Nat := 127

/-- The highest MIDI velocity. Velocity 0 means note-off in MIDI, so a note's
velocity is at least 1. -/
def maxVelocity : Nat := 127

/-- The loudest track volume, a gain of 2 (ADR 20). -/
def maxVolume : Nat := 2000

/-- The volume of a new track, a gain of 1. -/
def unityVolume : Nat := 1000

/-- The rightmost pan; 0 is leftmost (ADR 21). -/
def maxPan : Nat := 200

/-- The pan of a new track. -/
def centerPan : Nat := 100

/-- The highest id of a plugin's parameter. -/
def maxParameterId : Nat := 2 ^ 32 - 1

/-- The most frames an asset may have. -/
def maxFrames : Nat := 2 ^ 32 - 1

/-- The highest sample rate an asset may have. -/
def maxAssetRate : Nat := 2 ^ 32 - 1

/-! ## Tokens

The model keeps the tokens of a plugin and compares them, and gives them no
other meaning (ADR 41). -/

/-- Whether `text` is 64 lowercase hex digits. -/
def isHash (text : String) : Bool :=
  text.length == 64 && text.toList.all fun c => ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f')

/-- The hash of an asset (ADR 40) or of a plugin's state (ADR 41). -/
structure ContentHash where
  text : String
  valid : isHash text = true
  deriving Repr, DecidableEq

/-- Whether `text` is one word of 1 to 128 printable ASCII characters. -/
def isIdentifier (text : String) : Bool :=
  text.length > 0 && text.length ≤ 128 && text.toList.all fun c => '!' ≤ c && c ≤ '~'

/-- What a plugin is called in its format. -/
structure PluginIdentifier where
  text : String
  valid : isIdentifier text = true
  deriving Repr, DecidableEq

inductive PluginFormat where
  | clap
  | vst3
  | au
  deriving Repr, DecidableEq

/-! ## Project -/

/-- A value that a command gave to a parameter of a plugin. -/
structure Parameter where
  id : Nat
  /-- The bits of the value as a 64-bit float. -/
  value : UInt64
  deriving Repr, DecidableEq

/-- A plugin on a track (ADR 41). -/
structure Plugin where
  format : PluginFormat
  identifier : PluginIdentifier
  /-- The hash of the state, which holds a value of every parameter. -/
  state : Option ContentHash := none
  /-- The values set since the state, which apply on top of it. Ordered by
  id, with one value for each. -/
  parameters : List Parameter := []
  deriving Repr, DecidableEq

/-- A reference to an asset, a piece of audio (ADR 40). -/
structure AssetRef where
  hash : ContentHash
  frames : Nat
  /-- In samples per second. -/
  rate : Nat
  channels : Nat
  deriving Repr, DecidableEq

/-- A track's volume is its gain in thousandths (ADR 20). A muted track is not
heard, and when any track is soloed, only soloed tracks are (ADR 21). -/
structure Track where
  volume : Nat := unityVolume
  muted : Bool := false
  solo : Bool := false
  pan : Nat := centerPan
  plugin : Option Plugin := none
  /-- What the plugin played when the track was frozen (ADR 41). -/
  freeze : Option AssetRef := none
  deriving Repr, DecidableEq

/-- From `tick` onwards a quarter note lasts `usPerQuarter` microseconds. -/
structure TempoChange where
  tick : Tick
  usPerQuarter : Nat
  deriving Repr, DecidableEq

/-- A MIDI note, starting `start` ticks after the start of its clip (ADR 14). -/
structure Note where
  start : Tick
  length : Nat
  pitch : Nat
  velocity : Nat
  deriving Repr, DecidableEq

/-- The tick just past the end of the note, relative to its clip. -/
def Note.stop (n : Note) : Tick := n.start + n.length

/-- Two notes overlap when they share a pitch and a tick. -/
def Note.overlaps (a b : Note) : Bool :=
  a.pitch == b.pitch && a.start < b.stop && b.start < a.stop

/-- The order of notes in a clip: by start, then pitch. -/
def Note.before (a b : Note) : Bool :=
  a.start < b.start || (a.start == b.start && a.pitch < b.pitch)

structure Clip where
  id : Nat
  track : Nat
  start : Tick
  length : Nat
  /-- Ordered by start, then pitch. -/
  notes : List Note := []
  deriving Repr, DecidableEq

/-- The tick just past the end of the clip. -/
def Clip.stop (c : Clip) : Tick := c.start + c.length

/-- Two clips overlap when they share a track and a tick. -/
def Clip.overlaps (a b : Clip) : Bool :=
  a.track == b.track && a.start < b.stop && b.start < a.stop

/-- A project. The id the next created clip receives is not part of it but of
the history, so that undo does not reissue ids (ADR 10). -/
structure Project where
  tracks : List Track
  /-- The gain of every note in thousandths, as a track's volume is (ADR 24). -/
  masterVolume : Nat := unityVolume
  /-- Ordered by tick, starting at tick 0. -/
  tempo : List TempoChange
  /-- Ordered by id. -/
  clips : List Clip
  deriving Repr, DecidableEq

def Project.trackCount (p : Project) : Nat := p.tracks.length

/-- An empty project at 120 BPM. -/
def Project.initial : Project :=
  { tracks := [], tempo := [⟨0, 500000⟩], clips := [] }

inductive Command where
  | addTrack
  | addClip (track : Nat) (start : Tick) (length : Nat)
  /-- Move a clip to `track`, starting at `start`. -/
  | moveClip (id : Nat) (track : Nat) (start : Tick)
  /-- Split a clip in two at `tick`, which must lie strictly inside it. -/
  | splitClip (id : Nat) (tick : Tick)
  | deleteClip (id : Nat)
  /-- Set the tempo from `tick` onwards, replacing a change already there. -/
  | setTempo (tick : Tick) (usPerQuarter : Nat)
  | removeTempo (tick : Tick)
  /-- Add a note to a clip, `start` ticks after the start of the clip. -/
  | addNote (id : Nat) (start : Tick) (length : Nat) (pitch : Nat) (velocity : Nat)
  /-- Remove the note of `pitch` that starts `start` ticks into a clip. -/
  | removeNote (id : Nat) (start : Tick) (pitch : Nat)
  | setTrackVolume (track : Nat) (volume : Nat)
  | setTrackMute (track : Nat) (muted : Bool)
  | setTrackSolo (track : Nat) (solo : Bool)
  | setTrackPan (track : Nat) (pan : Nat)
  | setMasterVolume (volume : Nat)
  /-- Give a track a plugin, in place of the one it has. -/
  | setPlugin (track : Nat) (format : PluginFormat) (identifier : PluginIdentifier)
  | removePlugin (track : Nat)
  /-- Set the state of a track's plugin, which replaces every parameter. -/
  | setPluginState (track : Nat) (state : ContentHash)
  | setPluginParameter (track : Nat) (id : Nat) (value : UInt64)
  /-- Record the audio that a track's plugin plays. -/
  | freezeTrack (track : Nat) (asset : AssetRef)
  deriving Repr, DecidableEq

inductive Error where
  | emptyClip
  | unknownTrack
  | unknownClip
  | outOfRange
  | overlap
  | splitOutsideClip
  | invalidTempo
  | initialTempo
  | noTempoChange
  | emptyNote
  | invalidNote
  | noteOutsideClip
  | noteOverlap
  | unknownNote
  | invalidVolume
  | invalidPan
  | noPlugin
  | invalidParameter
  | invalidAsset
  | nothingToUndo
  | nothingToRedo
  deriving Repr, DecidableEq

def Project.findClip (p : Project) (id : Nat) : Option Clip :=
  p.clips.find? (·.id == id)

/-- Whether `c` overlaps a clip of the project other than itself. -/
def Project.collides (p : Project) (c : Clip) : Bool :=
  p.clips.any fun other => other.id != c.id && c.overlaps other

def Project.replaceClip (p : Project) (c : Clip) : List Clip :=
  p.clips.map fun other => if other.id == c.id then c else other

/-- Insert a tempo change, keeping the list ordered and one change per tick. -/
def insertTempo (change : TempoChange) : List TempoChange → List TempoChange
  | [] => [change]
  | head :: rest =>
    if change.tick < head.tick then change :: head :: rest
    else if change.tick == head.tick then change :: rest
    else head :: insertTempo change rest

/-- Insert a note, keeping the notes ordered by start, then pitch. -/
def insertNote (note : Note) : List Note → List Note
  | [] => [note]
  | head :: rest =>
    if note.before head then note :: head :: rest
    else head :: insertNote note rest

/-- Insert a parameter, keeping the list ordered and one value per id. -/
def insertParameter (parameter : Parameter) : List Parameter → List Parameter
  | [] => [parameter]
  | head :: rest =>
    if parameter.id < head.id then parameter :: head :: rest
    else if parameter.id == head.id then parameter :: rest
    else head :: insertParameter parameter rest

/-- Whether the numbers of an asset are in range. -/
def AssetRef.wellFormed (a : AssetRef) : Bool :=
  a.frames > 0 && a.frames ≤ maxFrames && a.rate > 0 && a.rate ≤ maxAssetRate
    && (a.channels == 1 || a.channels == 2)

/-- The notes of a track, each starting at a tick of the song, ordered by
start, then pitch. No two notes of a track share both, so the order does not
depend on the clips that hold them. -/
def Project.songNotes (p : Project) (track : Nat) : List Note :=
  let notes := p.clips.filter (·.track == track) |>.flatMap fun clip =>
    clip.notes.map fun note => { note with start := clip.start + note.start }
  notes.mergeSort fun a b => !b.before a

/-- Everything that decides what a frozen track would play (ADR 41). -/
structure Played where
  tempo : List TempoChange
  notes : List Note
  plugin : Option Plugin
  deriving Repr, DecidableEq

/-- What `track` would play if it were frozen. -/
def Project.played (p : Project) (track : Nat) : Played :=
  { tempo := p.tempo
    notes := p.songNotes track
    plugin := p.tracks[track]?.bind (·.plugin) }

/-- `after` without the freeze of each track that would play something else
than in `before`. -/
def Project.thaw (before after : Project) : Project :=
  { after with tracks := after.tracks.mapIdx fun track t =>
      if before.played track = after.played track then t else { t with freeze := none } }

/-- What a command does before `step` removes the freezes that it makes stale.
Checks run in the order written, which fixes the error reported when several
apply. -/
def perform (p : Project) (nextClipId : Nat) : Command → Except Error (Project × Nat)
  | .addTrack => pure ({ p with tracks := p.tracks ++ [{}] }, nextClipId)
  | .addClip track start length => do
    if length == 0 then throw .emptyClip
    if track ≥ p.trackCount then throw .unknownTrack
    if start + length > maxTick then throw .outOfRange
    let clip : Clip := { id := nextClipId, track, start, length }
    if p.collides clip then throw .overlap
    pure ({ p with clips := p.clips ++ [clip] }, nextClipId + 1)
  | .moveClip id track start => do
    let some clip := p.findClip id | throw .unknownClip
    if track ≥ p.trackCount then throw .unknownTrack
    if start + clip.length > maxTick then throw .outOfRange
    let moved := { clip with track, start }
    if p.collides moved then throw .overlap
    pure ({ p with clips := p.replaceClip moved }, nextClipId)
  | .splitClip id tick => do
    let some clip := p.findClip id | throw .unknownClip
    if tick ≤ clip.start || tick ≥ clip.stop then throw .splitOutsideClip
    -- Notes are relative to their clip. A note that starts before the split
    -- stays in the left clip and ends at the split at the latest (ADR 14).
    let offset := tick - clip.start
    let left := { clip with
      length := offset
      notes := clip.notes.filter (·.start < offset) |>.map fun n =>
        { n with length := min n.length (offset - n.start) } }
    let right : Clip :=
      { id := nextClipId, track := clip.track, start := tick, length := clip.stop - tick
        notes := clip.notes.filter (·.start ≥ offset) |>.map fun n =>
          { n with start := n.start - offset } }
    pure ({ p with clips := p.replaceClip left ++ [right] }, nextClipId + 1)
  | .deleteClip id => do
    let some _ := p.findClip id | throw .unknownClip
    pure ({ p with clips := p.clips.filter (·.id != id) }, nextClipId)
  | .setTempo tick usPerQuarter => do
    if usPerQuarter == 0 || usPerQuarter > maxUsPerQuarter then throw .invalidTempo
    if tick > maxTick then throw .outOfRange
    pure ({ p with tempo := insertTempo ⟨tick, usPerQuarter⟩ p.tempo }, nextClipId)
  | .removeTempo tick => do
    if tick == 0 then throw .initialTempo
    if !p.tempo.any (·.tick == tick) then throw .noTempoChange
    pure ({ p with tempo := p.tempo.filter (·.tick != tick) }, nextClipId)
  | .addNote id start length pitch velocity => do
    let some clip := p.findClip id | throw .unknownClip
    if length == 0 then throw .emptyNote
    if pitch > maxPitch || velocity == 0 || velocity > maxVelocity then throw .invalidNote
    if start + length > clip.length then throw .noteOutsideClip
    let note : Note := { start, length, pitch, velocity }
    if clip.notes.any note.overlaps then throw .noteOverlap
    let clip := { clip with notes := insertNote note clip.notes }
    pure ({ p with clips := p.replaceClip clip }, nextClipId)
  | .removeNote id start pitch => do
    let some clip := p.findClip id | throw .unknownClip
    let named (n : Note) := n.start == start && n.pitch == pitch
    if !clip.notes.any named then throw .unknownNote
    let clip := { clip with notes := clip.notes.filter (!named ·) }
    pure ({ p with clips := p.replaceClip clip }, nextClipId)
  | .setTrackVolume track volume => do
    let some t := p.tracks[track]? | throw .unknownTrack
    if volume > maxVolume then throw .invalidVolume
    pure ({ p with tracks := p.tracks.set track { t with volume } }, nextClipId)
  | .setTrackMute track muted => do
    let some t := p.tracks[track]? | throw .unknownTrack
    pure ({ p with tracks := p.tracks.set track { t with muted } }, nextClipId)
  | .setTrackSolo track solo => do
    let some t := p.tracks[track]? | throw .unknownTrack
    pure ({ p with tracks := p.tracks.set track { t with solo } }, nextClipId)
  | .setTrackPan track pan => do
    let some t := p.tracks[track]? | throw .unknownTrack
    if pan > maxPan then throw .invalidPan
    pure ({ p with tracks := p.tracks.set track { t with pan } }, nextClipId)
  | .setMasterVolume volume => do
    if volume > maxVolume then throw .invalidVolume
    pure ({ p with masterVolume := volume }, nextClipId)
  | .setPlugin track format identifier => do
    let some t := p.tracks[track]? | throw .unknownTrack
    let plugin : Plugin := { format, identifier }
    -- The freeze goes even when the plugin is the one the track has.
    let t := { t with plugin := some plugin, freeze := none }
    pure ({ p with tracks := p.tracks.set track t }, nextClipId)
  | .removePlugin track => do
    let some t := p.tracks[track]? | throw .unknownTrack
    let some _ := t.plugin | throw .noPlugin
    let t := { t with plugin := none, freeze := none }
    pure ({ p with tracks := p.tracks.set track t }, nextClipId)
  | .setPluginState track state => do
    let some t := p.tracks[track]? | throw .unknownTrack
    let some plugin := t.plugin | throw .noPlugin
    let plugin := { plugin with state := some state, parameters := [] }
    pure ({ p with tracks := p.tracks.set track { t with plugin := some plugin } }, nextClipId)
  | .setPluginParameter track id value => do
    let some t := p.tracks[track]? | throw .unknownTrack
    let some plugin := t.plugin | throw .noPlugin
    if id > maxParameterId then throw .invalidParameter
    let plugin := { plugin with parameters := insertParameter ⟨id, value⟩ plugin.parameters }
    pure ({ p with tracks := p.tracks.set track { t with plugin := some plugin } }, nextClipId)
  | .freezeTrack track asset => do
    let some t := p.tracks[track]? | throw .unknownTrack
    let some _ := t.plugin | throw .noPlugin
    if !asset.wellFormed then throw .invalidAsset
    pure ({ p with tracks := p.tracks.set track { t with freeze := some asset } }, nextClipId)

/-- Apply a command to `p`, where `nextClipId` is the id the next created clip
receives. Returns the project and the id after the command. A rejected command
leaves no trace: the caller keeps the project and the id it had. An accepted
one removes the freeze of each track that would now play something else
(ADR 41). `freezeTrack` changes nothing that a track plays, so it removes no
freeze. -/
def step (p : Project) (nextClipId : Nat) (command : Command) :
    Except Error (Project × Nat) := do
  let (after, nextClipId) ← perform p nextClipId command
  pure (p.thaw after, nextClipId)

/-- `ppq` times the microseconds from the first tempo change to `tick`. -/
def microsTimesPpq : List TempoChange → Tick → Nat
  | [], _ => 0
  | [last], tick => (tick - last.tick) * last.usPerQuarter
  | current :: next :: rest, tick =>
    if tick ≤ next.tick then (tick - current.tick) * current.usPerQuarter
    else
      (next.tick - current.tick) * current.usPerQuarter + microsTimesPpq (next :: rest) tick

/-- The time of `tick` in microseconds from the start, rounded down. -/
def Project.tickToMicros (p : Project) (tick : Tick) : Nat :=
  microsTimesPpq p.tempo tick / ppq

/-! ## Invariant -/

/-- Tempo changes start at tick 0, are strictly ordered and are in range. -/
def tempoWellFormed : List TempoChange → Bool
  | [] => false
  | first :: rest =>
    first.tick == 0 && ordered (first :: rest)
where
  ordered : List TempoChange → Bool
    | [] => true
    | [last] => valid last
    | current :: next :: rest =>
      valid current && current.tick < next.tick && ordered (next :: rest)
  valid (change : TempoChange) : Bool :=
    change.usPerQuarter > 0 && change.usPerQuarter ≤ maxUsPerQuarter && change.tick ≤ maxTick

/-- Notes are non-empty, inside the clip, valid MIDI, ordered by start then
pitch, and no two of one pitch overlap. -/
def notesWellFormed (c : Clip) : Bool :=
  c.notes.all (fun n =>
    n.length > 0 && n.stop ≤ c.length && n.pitch ≤ maxPitch
      && n.velocity > 0 && n.velocity ≤ maxVelocity)
    && disjoint c.notes && ordered c.notes
where
  disjoint : List Note → Bool
    | [] => true
    | n :: rest => !rest.any n.overlaps && disjoint rest
  ordered : List Note → Bool
    | [] => true
    | [_] => true
    | current :: next :: rest => current.before next && ordered (next :: rest)

/-- Clips are non-empty, in range, on existing tracks, ordered by id below
`nextClipId`, no two overlap, and their notes are well-formed. -/
def clipsWellFormed (p : Project) (nextClipId : Nat) : Bool :=
  p.clips.all (fun c =>
    c.length > 0 && c.stop ≤ maxTick && c.track < p.trackCount && c.id < nextClipId
      && !p.collides c && notesWellFormed c)
    && ordered p.clips
where
  ordered : List Clip → Bool
    | [] => true
    | [_] => true
    | current :: next :: rest => current.id < next.id && ordered (next :: rest)

/-- Every track's volume and pan, and the master volume, are in range. -/
def tracksWellFormed (p : Project) : Bool :=
  p.tracks.all (fun t => t.volume ≤ maxVolume && t.pan ≤ maxPan)
    && p.masterVolume ≤ maxVolume

/-- The ids of the parameters are in range and strictly ordered. -/
def Plugin.wellFormed (plugin : Plugin) : Bool :=
  plugin.parameters.all (·.id ≤ maxParameterId) && ordered plugin.parameters
where
  ordered : List Parameter → Bool
    | [] => true
    | [_] => true
    | current :: next :: rest => current.id < next.id && ordered (next :: rest)

/-- Every plugin is well-formed, and every freeze is of a track with a plugin
and has an asset in range. -/
def pluginsWellFormed (p : Project) : Bool :=
  p.tracks.all fun t =>
    t.plugin.all (·.wellFormed) && t.freeze.all fun asset => t.plugin.isSome && asset.wellFormed

/-- `p` is well-formed when the next created clip receives `nextClipId`. -/
def Project.wellFormed (p : Project) (nextClipId : Nat) : Bool :=
  pluginsWellFormed p && tracksWellFormed p && tempoWellFormed p.tempo
    && clipsWellFormed p nextClipId

/-! ## Properties -/

theorem initial_wellFormed : Project.initial.wellFormed 0 = true := by decide

/-- An accepted command is what `perform` accepts, without stale freezes. -/
theorem step_perform {p q : Project} {n n' : Nat} {c : Command}
    (ok : step p n c = .ok (q, n')) :
    ∃ after, perform p n c = .ok (after, n') ∧ q = p.thaw after := by
  unfold step at ok
  cases performed : perform p n c with
  | error e => simp [performed, bind, Except.bind] at ok
  | ok result =>
    simp only [performed, bind, Except.bind, pure, Except.pure, Except.ok.injEq,
      Prod.mk.injEq] at ok
    obtain ⟨rfl, rfl⟩ := ok
    exact ⟨result.1, rfl, rfl⟩

/-- A command never lowers the id the next created clip receives. -/
theorem step_nextClipId_le (p q : Project) (n n' : Nat) (c : Command)
    (ok : step p n c = .ok (q, n')) : n ≤ n' := by
  replace ok := step_perform ok
  obtain ⟨after, ok, rfl⟩ := ok
  cases c <;> simp only [perform] at ok <;>
    repeat' (first
      | split at ok
      | simp_all [bind, Except.bind, pure, Except.pure, throw, throwThe, MonadExceptOf.throw])
  all_goals omega

/-- Replacing a clip keeps the ids: every clip after it has an id some clip had
before. -/
theorem replaceClip_ids (p : Project) (c x : Clip) (mem : x ∈ p.replaceClip c) :
    x.id ∈ p.clips.map (·.id) := by
  simp only [Project.replaceClip, List.mem_map] at mem ⊢
  obtain ⟨other, mem, eq⟩ := mem
  split at eq
  · rename_i same
    subst eq
    exact ⟨other, mem, by simpa using beq_iff_eq.mp same⟩
  · subst eq
    exact ⟨other, mem, rfl⟩

/-- A clip that a command creates receives an id from `n` up to the returned
one, so no id issued before the command. -/
theorem step_new_clip_ids (p q : Project) (n n' : Nat) (c : Command)
    (ok : step p n c = .ok (q, n')) :
    ∀ clip ∈ q.clips, clip.id ∉ p.clips.map (·.id) → n ≤ clip.id ∧ clip.id < n' := by
  replace ok := step_perform ok
  obtain ⟨after, ok, rfl⟩ := ok
  intro clip mem fresh
  replace mem : clip ∈ after.clips := mem
  -- A clip the command kept or replaced has an id the project had.
  have kept : clip ∉ p.clips := fun mem => fresh (List.mem_map_of_mem mem)
  have replaced : ∀ c, clip ∉ p.replaceClip c :=
    fun c mem => fresh (replaceClip_ids p c clip mem)
  cases c <;> simp only [perform] at ok <;>
    repeat' (first
      | split at ok
      | simp_all [bind, Except.bind, pure, Except.pure, throw, throwThe, MonadExceptOf.throw])
  all_goals obtain ⟨rfl, rfl⟩ := ok
  all_goals simp_all

/-- Splitting a clip keeps the onset of every note: some clip after the split
has a note of the same pitch and velocity starting at the same tick (ADR 14). -/
theorem splitClip_keeps_onsets (p q : Project) (n n' id tick : Nat) (clip : Clip)
    (note : Note) (found : p.findClip id = some clip) (mem : note ∈ clip.notes)
    (ok : step p n (.splitClip id tick) = .ok (q, n')) :
    ∃ c ∈ q.clips, ∃ m ∈ c.notes,
      c.start + m.start = clip.start + note.start ∧ m.pitch = note.pitch
        ∧ m.velocity = note.velocity := by
  replace ok := step_perform ok
  obtain ⟨after, ok, rfl⟩ := ok
  show ∃ c ∈ after.clips, _
  have inClips : clip ∈ p.clips := List.mem_of_find?_eq_some found
  have sameId : clip.id = id := by
    simpa using List.find?_some found
  simp only [perform, found] at ok
  split at ok
  · simp_all [throw, throwThe, MonadExceptOf.throw, bind, Except.bind]
  · simp only [pure, Except.pure, Except.ok.injEq, Prod.mk.injEq] at ok
    obtain ⟨rfl, rfl⟩ := ok
    rename_i inside
    simp only [Bool.or_eq_true, decide_eq_true_eq, not_or, Nat.not_le] at inside
    by_cases early : note.start < tick - clip.start
    · refine ⟨{ clip with
          length := tick - clip.start
          notes := clip.notes.filter (·.start < tick - clip.start) |>.map fun n =>
            { n with length := min n.length (tick - clip.start - n.start) } }, ?_, ?_⟩
      · refine List.mem_append_left _ (List.mem_map.mpr ⟨clip, inClips, ?_⟩)
        simp [sameId]
      · exact ⟨{ note with length := min note.length (tick - clip.start - note.start) },
          List.mem_map.mpr ⟨note, List.mem_filter.mpr ⟨mem, by simpa using early⟩, rfl⟩,
          rfl, rfl, rfl⟩
    · refine ⟨_, List.mem_append_right _ (List.mem_singleton_self _), ?_⟩
      refine ⟨{ note with start := note.start - (tick - clip.start) },
        List.mem_map.mpr ⟨note, List.mem_filter.mpr ⟨mem, by simpa using early⟩, rfl⟩,
        ?_, rfl, rfl⟩
      have after : tick - clip.start ≤ note.start := Nat.not_lt.mp early
      have inside : clip.start < tick := inside.1
      show tick + (note.start - (tick - clip.start)) = clip.start + note.start
      omega

/-- Later ticks are never earlier in time. -/
theorem microsTimesPpq_monotone :
    ∀ (tempo : List TempoChange) (a b : Tick), a ≤ b →
      microsTimesPpq tempo a ≤ microsTimesPpq tempo b
  | [], _, _, _ => Nat.le_refl _
  | [last], a, b, le => by
    simp only [microsTimesPpq]
    exact Nat.mul_le_mul_right _ (Nat.sub_le_sub_right le _)
  | current :: next :: rest, a, b, le => by
    have ih := microsTimesPpq_monotone (next :: rest) a b le
    simp only [microsTimesPpq]
    split <;> split
    · exact Nat.mul_le_mul_right _ (Nat.sub_le_sub_right le _)
    · rename_i before _
      exact Nat.le_trans (Nat.mul_le_mul_right _ (Nat.sub_le_sub_right before _))
        (Nat.le_add_right _ _)
    · rename_i after before
      exact absurd (Nat.le_trans le before) after
    · exact Nat.add_le_add_left ih _

theorem tickToMicros_monotone (p : Project) (a b : Tick) (le : a ≤ b) :
    p.tickToMicros a ≤ p.tickToMicros b :=
  Nat.div_le_div_right (microsTimesPpq_monotone p.tempo a b le)

end Pathos
