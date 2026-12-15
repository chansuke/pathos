import Lean

/-!
# Window close policy (ADR 42)

A separate, executable projection of PathosWindow::update. The core
specification and its audited declarations are unchanged. A row describes
the state *after* applying the runtime's edits, saved metadata and plugin
snapshot. It does not assert that a snapshot is authentic or ordered.
-/

set_option warningAsError true

namespace WindowProtocol

/-- (remaining close intent, permission to emit a non-discard close). -/
def afterSave (intent waiting completed failed dirty : Bool) : Bool × Bool :=
  let terminal := !waiting && (completed || failed)
  (intent && !terminal, intent && terminal && completed && !failed && !dirty)

theorem close_requires_success (intent waiting completed failed dirty : Bool) :
    (afterSave intent waiting completed failed dirty).2 = true ↔
      intent = true ∧ waiting = false ∧ completed = true ∧
        failed = false ∧ dirty = false := by
  cases intent <;> cases waiting <;> cases completed <;> cases failed <;>
    cases dirty <;> decide

theorem terminal_consumes_intent (intent completed failed dirty : Bool)
    (terminal : completed = true ∨ failed = true) :
    (afterSave intent false completed failed dirty).1 = false := by
  rcases terminal with h | h
  · subst completed
    cases intent <;> cases failed <;> cases dirty <;> decide
  · subst failed
    cases intent <;> cases completed <;> cases dirty <;> decide

/-- A save-wait callback belongs only to its still-active generation. -/
def acceptsTimer (active : Option Nat) (generation : Nat) : Bool :=
  decide (active = some generation)

theorem timer_requires_current_generation (active : Option Nat) (generation : Nat) :
    acceptsTimer active generation = true ↔ active = some generation := by
  simp [acceptsTimer]

def bit (b : Bool) : String := if b then "1" else "0"

end WindowProtocol

/-- The committed fixture is exhaustively checked against this model in CI.
The Rust test sends the same inputs through the real feature, not a Rust
translation of afterSave. -/
def main : IO Unit := do
  for intent in [false, true] do
    for waiting in [false, true] do
      for completed in [false, true] do
        for failed in [false, true] do
          for dirty in [false, true] do
            let (nextIntent, close) :=
              WindowProtocol.afterSave intent waiting completed failed dirty
            let row := [intent, waiting, completed, failed, dirty, nextIntent, close]
            IO.println (" ".intercalate (row.map WindowProtocol.bit))
