# Module Rules: `codegrid-symbolic`

## Responsibility

Execute one concrete CodeGrid VM path while constructing solver-neutral byte,
Boolean, and byte-array expressions, path conditions, symbolic outputs, and
detached execution trace data. Consume only verified programs and explicit
inputs, seed, and execution limits.

## Allowed dependency and call direction

- This crate may depend only on `codegrid-vm`, `codegrid-ir`, and
  `codegrid-model` among workspace crates.
- The caller owns compilation and passes `VerifiedProgram`; this crate does not
  parse source or accept unchecked IR.
- Adapters may translate the typed expression arena into solver input and may
  apply their own input-domain, expected-output, and verification policies.

## Prohibited

- Do not depend on a solver, SMT syntax, JSON, UI, browser/WASM ABI, CLI, game
  policy, clock, filesystem, network, or operating-system services.
- Do not implement another VM or infer execution from source layout. Drive every
  path through the shared `codegrid-vm` and use committed VM events/snapshots.
- Keep unsupported symbolic paths, VM faults, runtime errors, and resource
  limits distinguishable in the public result types.

## Validation

Add focused tests for expression structure, path guards, calls and Folded
Blocks, memory, attachments, self-modifying code, output limits, and terminal
conditions. Preserve deterministic expression and trace ordering.
