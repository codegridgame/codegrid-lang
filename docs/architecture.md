# CodeGrid Language Stack Architecture

## Delivery sequence

The local delivery target is the Full language over one shared compiler and VM, surfaced through `codegrid check`, `codegrid run`, `codegrid debug`, the Rust LSP, VS Code, Runtime API, and browser/server WASM adapters. Existing host implementations cover only part of the Full language and must be revalidated against the expanded contracts.

The game repository owns game UI, levels, scenes, scoring, host evaluation, Steam integration, and telemetry. This repository owns the Full language, its compiler/VM, and language host adapters. Game evaluation and scene behavior are owned by the [Rust Game Runtime](../../bf-steam-wt/rust/docs/README.md); game hosts must not add a second source parser, validator, instruction table, or interpreter.

The VM's deterministic committed-step transitions and generic work-unit
ceiling remain language execution mechanisms. Runtime API and host JSON expose
committed steps and neutral yield reasons only. Candidate-local `StepFootprint`
observations are available through the Rust prepared-step API for a host to
apply its own policy; cumulative operation, code-cell, memory-address, stack,
Game resource accounting, counters, and scoring belong to the Rust Game Runtime.

## Workspace layers

Create crates as their implementation milestone begins. Do not add empty placeholders solely to reserve directory names.

```text
codegrid/
  spec/                         Full source, VM, IR, and host specifications
  docs/                         Architecture, IR, decisions, roadmap, tests
  crates/
    codegrid-model/              Shared values and instruction inventory
    codegrid-syntax/             Lexer, source structure, UTF-8 byte spans
    codegrid-hir/                Resolved source-level representation
    codegrid-ir/                 Versioned executable representation and verifier
    codegrid-compiler/           Source validation and lowering to verified IR
    codegrid-vm/                 Deterministic transition engine and snapshots
    codegrid-symbolic/           Solver-neutral expressions over concrete VM paths
    codegrid-cli/                Native check/run commands and host I/O
    codegrid-lsp/                Static editor-language services
    codegrid-runtime-api/         Versioned host requests and instance lifecycle
    codegrid-wasm-browser/        Browser ABI adapter
    codegrid-wasm-server/         Server ABI adapter
  editors/vscode/                TypeScript editor client without language semantics
  tests/                         Shared fixtures
  examples/                      Full language programs
```

## Dependency direction

Every arrow means “depends on.”

```mermaid
graph TD
  syntax[codegrid-syntax] --> model[codegrid-model]
  hir[codegrid-hir] --> syntax
  hir --> model
  ir[codegrid-ir] --> model
  compiler[codegrid-compiler] --> syntax
  compiler --> hir
  compiler --> ir
  compiler --> model
  vm[codegrid-vm] --> ir
  vm --> model
  symbolic[codegrid-symbolic] --> vm
  symbolic --> ir
  symbolic --> model
  cli[codegrid-cli] --> compiler
  cli --> ir
  cli --> model
  cli --> syntax
  cli --> vm
  lsp[codegrid-lsp] --> compiler
  lsp --> model
  lsp --> syntax
  runtime_api[codegrid-runtime-api] --> compiler
  runtime_api --> ir
  runtime_api --> model
  runtime_api --> vm
  browser[codegrid-wasm-browser] --> runtime_api
  server[codegrid-wasm-server] --> runtime_api
```

Required constraints:

- `codegrid-model` depends on no higher layer.
- `codegrid-syntax` depends only on model; `codegrid-hir` may depend on model and syntax; `codegrid-ir` depends only on model.
- Compiler depends on HIR, IR, model, and syntax. VM depends only on verified IR and model.
- `codegrid-symbolic` depends on the VM, verified IR, and model; it runs concrete VM transitions and records solver-neutral expressions. Solver adapters stay outside this crate.
- CLI composes compiler and VM directly at the process boundary. It may use syntax/model/IR types for diagnostics and result conversion, but it does not define language rules.
- LSP uses compiler and syntax APIs, never the VM. Runtime API composes compiler and VM for later host adapters.
- Browser and server adapters depend on Runtime API and contain only host ABI conversion and lifecycle glue.

Keep the dependency graph one-way and do not introduce dependency cycles or a parallel `codegrid-core` model. Every implemented crate and editor package has a local English `AGENTS.md` consistent with its actual Cargo/package dependencies.

## Shared semantic core

The source-to-execution pipeline is:

```text
UTF-8 source
    -> syntax and byte spans
    -> resolved HIR
    -> static validation and lowering
    -> verified IR
    -> deterministic VM
    -> CLI or a later host adapter
```

The source specification owns Full source acceptance. The model crate is the canonical Full instruction and attachment inventory. The compiler is the only source acceptance and IR construction path. The VM accepts only verified IR and receives explicit input, seed, limits, and initial state as data. It returns results without performing host I/O.

The VM also exposes a host-neutral batch runner for independent input cases over one already verified program. Each case resets all mutable runtime state, and the caller advances execution in bounded slices under per-case step, per-transition work, optional total committed-step, and optional output-count limits. Batch results contain complete output and neutral runtime code-change summaries without collecting full per-transition event traces. Existing `Vm::step`, `run`, and prepared-step APIs retain their observation and transition behavior.

The semantic crates do not read paths, environment variables, networks, clocks, host randomness, or process state. They do not depend on CLI, LSP transport, editors, browsers, JavaScript bindings, operating-system I/O, game rules, `wasm-bindgen`, WASI, or a particular WASM runtime. Source spans remain UTF-8 byte offsets in core code; adapters convert them explicitly to editor position units.

## Version boundaries

Full version identities must be independently assigned and evolved:

| Contract | Full identity | Notes |
| --- | --- | --- |
| Source language | To be specified | Define whether `.cg` carries a version marker or the compiler selects the Full profile. |
| Executable IR | To be specified | Version the Full payload shape and require verifier validation. |
| Native CLI result | To be specified | Independent of source, IR, Runtime API, and WASM ABI versions. |
| Runtime API | To be specified | Host-neutral Full lifecycle contract used by both WASM adapters. |
| Server WASM ABI | To be specified | No-import contract, independent from Runtime API and CLI result versions. |

Do not infer source language support from an IR, Runtime API, or ABI version. Never treat Rust struct memory layout as a public interchange format.

## CLI boundary

`codegrid-cli` owns file access, argument parsing, input conversion, process exit codes, terminal diagnostics, and JSON serialization. It calls the shared compiler for Full `check`, `run`, and `debug`, then passes verified programs and explicit run data to the shared VM. Full execution configuration includes input, seed, generic step and work-unit ceilings, and initial memory. Exact option spellings and result schema belong in the Full [CLI contract](cli.md). Game level evaluation has no CLI command in this repository; its current authority is the Rust Game Runtime.

Native CLI acceptance is separate from WASM portability and parity. A successful native CLI gate proves only the documented native behavior.

## LSP and WASM host boundaries

The LSP owns JSON-RPC transport and document lifecycle. It delegates Full source acceptance, symbols, and diagnostics to shared APIs and converts UTF-8 byte spans to UTF-16 positions at the protocol boundary. The editor extension remains a client and may not implement another parser, validator, instruction inventory, or interpreter.

Browser and server WASM hosts use the same semantic crates through versioned host data contracts. Each adapter owns only ABI conversion and host lifecycle. The server remains authoritative for server-controlled outcomes and compiles source itself or verifies a specified IR format. Handles are runtime-local, requests are bounded, and JavaScript `Number` must not carry wide integers, seeds, Page values, or memory addresses outside its exact integer range.

Runtime API, server ABI, and CLI results are separate versioned contracts. A `wasm32` compile alone establishes portability only; claim parity only after comparing results in actual native, browser, and server hosts.
