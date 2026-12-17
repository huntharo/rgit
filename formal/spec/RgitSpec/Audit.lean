import Lean
import RgitSpec

open Lean Elab Command

private def specDeclaration (env : Environment) (name : Name) : Bool :=
  match env.getModuleIdxFor? name with
  | some idx => (`RgitSpec).isPrefixOf env.header.moduleNames[idx]!
  | none => false

private def checkDependencies (name : Name) : CommandElabM Unit := do
  for dependency in ← collectAxioms name do
    unless dependency == `propext ||
        (dependency == `Classical.choice && !(`RgitSpec.Pack.Repack).isPrefixOf name) ||
        dependency == `Quot.sound do
      throwError "{name} depends on disallowed constant {dependency}"

/-- Validate an exact fully qualified ledger name in the imported model. -/
elab "#audit_theorem " declaration:ident : command => do
  let name := declaration.getId
  let env ← getEnv
  unless specDeclaration env name do
    throwErrorAt declaration "{name} is not a declaration in RgitSpec"
  unless (env.find? name).any (fun info => match info with
      | .thmInfo _ => true
      | _ => false) do
    throwErrorAt declaration "{name} is not a theorem"
  checkDependencies name

/-- Inspect every declaration originating in the model, including private
helpers and declarations the ledger does not name. -/
elab "#audit_spec" : command => do
  let env ← getEnv
  let names := env.constants.fold (init := #[]) fun names name _ =>
    if specDeclaration env name then names.push name else names
  for name in names do
    checkDependencies name

#audit_spec
#print axioms RgitSpec.WriteLifecycle.crash_safety
