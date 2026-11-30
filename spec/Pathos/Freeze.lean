import Pathos.Project

/-!
# Freezing

A freeze stays on a track only while the track plays what it played when it was
frozen (ADR 41).
-/

namespace Pathos

/-- The freeze of `track`, if the project has the track and it is frozen. -/
def Project.freezeOf (p : Project) (track : Nat) : Option AssetRef :=
  p.tracks[track]?.bind (·.freeze)

/-- Whether a command is an edit of mixing, which changes how a track or the
song is heard and not what a track plays. -/
def Command.mixes : Command → Bool
  | .setTrackVolume .. | .setTrackMute .. | .setTrackSolo .. | .setTrackPan ..
  | .setMasterVolume .. => true
  | _ => false

/-- Removing stale freezes changes nothing that a track plays. -/
theorem played_thaw (p after : Project) (track : Nat) :
    (p.thaw after).played track = after.played track := by
  have plugin : (p.thaw after).tracks[track]?.bind (·.plugin) =
      after.tracks[track]?.bind (·.plugin) := by
    simp only [Project.thaw, List.getElem?_mapIdx, Option.bind_map]
    congr 1
    funext t
    dsimp only [Function.comp]
    split <;> rfl
  simp only [Project.played, plugin]
  rfl

/-- A freeze is kept exactly when its track plays what it played before. -/
theorem freezeOf_thaw (p after : Project) (track : Nat) :
    (p.thaw after).freezeOf track =
      if p.played track = after.played track then after.freezeOf track else none := by
  simp only [Project.freezeOf, Project.thaw, List.getElem?_mapIdx, Option.bind_map]
  cases after.tracks[track]? with
  | none => simp
  | some t =>
    simp only [Option.bind_some, Function.comp]
    split <;> rfl

/-- Setting a track sets only its own freeze. -/
theorem freezeOf_set {p : Project} {changed : Nat} {t : Track} (new : Track) (track : Nat)
    (found : p.tracks[changed]? = some t) :
    { p with tracks := p.tracks.set changed new }.freezeOf track =
      if changed = track then new.freeze else p.freezeOf track := by
  have inRange := (List.getElem?_eq_some_iff.mp found).1
  simp only [Project.freezeOf, List.getElem?_set]
  split
  · simp
  · rfl

/-- Setting a track to one with its freeze keeps every freeze. -/
theorem freezeOf_set_same {p : Project} {changed : Nat} {t : Track} (new : Track) (track : Nat)
    (found : p.tracks[changed]? = some t) (same : new.freeze = t.freeze) :
    { p with tracks := p.tracks.set changed new }.freezeOf track = p.freezeOf track := by
  rw [freezeOf_set new track found]
  split
  · rename_i eq
    simp [Project.freezeOf, ← eq, found, same]
  · rfl

/-- Setting a track to one with its plugin changes nothing that a track plays. -/
theorem played_set_same {p : Project} {changed : Nat} {t : Track} (new : Track) (track : Nat)
    (found : p.tracks[changed]? = some t) (same : new.plugin = t.plugin) :
    { p with tracks := p.tracks.set changed new }.played track = p.played track := by
  have inRange := (List.getElem?_eq_some_iff.mp found).1
  have plugin : (p.tracks.set changed new)[track]?.bind (·.plugin) =
      p.tracks[track]?.bind (·.plugin) := by
    rw [List.getElem?_set]
    split
    · rename_i eq
      simp only [← eq, found, Option.bind_some, same]
    · rfl
  simp only [Project.played, plugin]
  rfl

/-- What `perform` does to the freeze of a track, for a command that does not
freeze it: it keeps the freeze, or it sets or removes the track's plugin. -/
theorem perform_freezeOf {p after : Project} {n n' : Nat} {c : Command} {track : Nat}
    (ok : perform p n c = .ok (after, n'))
    (other : ∀ asset, c ≠ .freezeTrack track asset) :
    after.freezeOf track = p.freezeOf track ∨
      after.freezeOf track = none ∧
        ((∃ format identifier, c = .setPlugin track format identifier) ∨
          (c = .removePlugin track ∧ after.played track ≠ p.played track)) := by
  cases c <;>
    simp only [perform, bind, Except.bind, pure, Except.pure, throw, throwThe,
      MonadExceptOf.throw] at ok <;> repeat' split at ok
  all_goals try (simp at ok; done)
  all_goals simp only [Except.ok.injEq, Prod.mk.injEq] at ok
  all_goals obtain ⟨rfl, rfl⟩ := ok
  -- The commands that change no track.
  all_goals try exact Or.inl rfl
  -- addTrack
  next =>
    left
    simp only [Project.freezeOf, List.getElem?_append]
    grind
  -- The others change one track. Most of them keep its freeze.
  all_goals try
    have found := ‹p.tracks[_]? = some _›
    refine Or.inl (freezeOf_set_same _ track found ?_)
    rfl
  -- setPlugin
  next changed format identifier _ _ found =>
    rw [freezeOf_set _ track found]
    split
    · rename_i eq
      exact Or.inr ⟨rfl, Or.inl ⟨format, identifier, by rw [eq]⟩⟩
    · exact Or.inl rfl
  -- removePlugin
  next changed _ t found _ plugin has =>
    rw [freezeOf_set _ track found]
    split
    · rename_i eq
      refine Or.inr ⟨rfl, Or.inr ⟨by rw [eq], fun same => ?_⟩⟩
      have inRange := (List.getElem?_eq_some_iff.mp found).1
      replace same := congrArg Played.plugin same
      simp only [Project.played, ← eq, List.getElem?_set_self inRange, found,
        Option.bind_some, has] at same
      cases same
    · exact Or.inl rfl
  -- freezeTrack
  next changed asset _ t found _ _ _ _ =>
    rw [freezeOf_set _ track found]
    split
    · rename_i eq
      exact absurd (by rw [eq]) (other asset)
    · exact Or.inl rfl

/-- A freeze that a command other than `freezeTrack` leaves in place was there
before it, and what its track plays is unchanged. -/
theorem step_freeze_unchanged (p q : Project) (n n' : Nat) (c : Command) (track : Nat)
    (asset : AssetRef) (ok : step p n c = .ok (q, n'))
    (other : ∀ asset, c ≠ .freezeTrack track asset)
    (frozen : q.freezeOf track = some asset) :
    q.played track = p.played track ∧ p.freezeOf track = some asset := by
  replace ok := step_perform ok
  obtain ⟨after, ok, rfl⟩ := ok
  rw [freezeOf_thaw] at frozen
  split at frozen
  · rename_i same
    refine ⟨(played_thaw p after track).trans same.symm, ?_⟩
    rcases perform_freezeOf ok other with kept | ⟨gone, _⟩
    · rwa [← kept]
    · simp [gone] at frozen
  · simp at frozen

/-- While what a track plays is unchanged, its freeze is kept, unless its
plugin is set again. -/
theorem step_keeps_freeze (p q : Project) (n n' : Nat) (c : Command) (track : Nat)
    (ok : step p n c = .ok (q, n'))
    (other : ∀ asset, c ≠ .freezeTrack track asset)
    (notSet : ∀ format identifier, c ≠ .setPlugin track format identifier)
    (same : q.played track = p.played track) :
    q.freezeOf track = p.freezeOf track := by
  replace ok := step_perform ok
  obtain ⟨after, ok, rfl⟩ := ok
  rw [played_thaw] at same
  rw [freezeOf_thaw, ite_eq_left same.symm]
  rcases perform_freezeOf ok other with kept | ⟨_, ⟨format, identifier, set⟩ | ⟨_, differs⟩⟩
  · exact kept
  · exact absurd set (notSet format identifier)
  · exact absurd same differs

/-- The edits of mixing keep every freeze. -/
theorem mixes_keeps_freezes (p q : Project) (n n' : Nat) (c : Command) (track : Nat)
    (mixes : c.mixes = true) (ok : step p n c = .ok (q, n')) :
    q.freezeOf track = p.freezeOf track := by
  refine step_keeps_freeze p q n n' c track ok ?_ ?_ ?_
  · rintro asset rfl; simp [Command.mixes] at mixes
  · rintro format identifier rfl; simp [Command.mixes] at mixes
  replace ok := step_perform ok
  obtain ⟨after, ok, rfl⟩ := ok
  rw [played_thaw]
  cases c <;> simp only [Command.mixes, Bool.false_eq_true] at mixes
  all_goals
    simp only [perform, bind, Except.bind, pure, Except.pure, throw, throwThe,
      MonadExceptOf.throw] at ok
    repeat' split at ok
  all_goals try (simp at ok; done)
  all_goals
    simp only [Except.ok.injEq, Prod.mk.injEq] at ok
    obtain ⟨rfl, rfl⟩ := ok
  -- setMasterVolume, which changes no track.
  all_goals try exact (rfl : Project.played _ track = Project.played p track)
  all_goals
    have found := ‹p.tracks[_]? = some _›
    refine played_set_same _ track found ?_
    rfl

/-- `setPlugin` removes the freeze of its track, even when it sets the plugin
that the track has. -/
theorem setPlugin_removes_freeze (p q : Project) (n n' track : Nat) (format : PluginFormat)
    (identifier : PluginIdentifier)
    (ok : step p n (.setPlugin track format identifier) = .ok (q, n')) :
    q.freezeOf track = none := by
  replace ok := step_perform ok
  obtain ⟨after, ok, rfl⟩ := ok
  rw [freezeOf_thaw]
  simp only [perform, pure, Except.pure, throw, throwThe, MonadExceptOf.throw] at ok
  split at ok
  · rename_i t found
    simp only [Except.ok.injEq, Prod.mk.injEq] at ok
    obtain ⟨rfl, rfl⟩ := ok
    rw [freezeOf_set _ track found]
    simp
  · simp at ok

/-- `freezeTrack` changes only the freeze of its track. -/
theorem freezeTrack_only_freeze (p q : Project) (n n' track : Nat) (asset : AssetRef)
    (ok : step p n (.freezeTrack track asset) = .ok (q, n')) :
    ∃ t, p.tracks[track]? = some t ∧ n' = n ∧
      q = { p with tracks := p.tracks.set track { t with freeze := some asset } } := by
  replace ok := step_perform ok
  obtain ⟨after, ok, rfl⟩ := ok
  simp only [perform, bind, Except.bind, pure, Except.pure, throw, throwThe,
    MonadExceptOf.throw] at ok
  repeat' split at ok
  all_goals try (simp at ok; done)
  rename_i t found _ _ _ _
  simp only [Except.ok.injEq, Prod.mk.injEq] at ok
  obtain ⟨rfl, rfl⟩ := ok
  refine ⟨t, found, rfl, ?_⟩
  have same (track' : Nat) := played_set_same { t with freeze := some asset } track' found rfl
  have kept : p.tracks.mapIdx (fun _ t => t) = p.tracks :=
    List.ext_getElem? fun i => by simp [List.getElem?_mapIdx]
  simp [Project.thaw, same, kept]

end Pathos
