//! The Wasmtime Component Model host (arch-08 §5). Feature-gated behind `wasm-host` so the
//! native-builtin dispatch foundation builds without pulling Wasmtime. Provides: an `Engine`
//! configured with component-model + async + epoch interruption + the pooling allocator
//! (R-ARCH-EXT-011/012); a `ResourceLimiter` memory cap; a background epoch driver that preempts a
//! runaway guest; and one `Store` per loaded extension behind an async `Mutex` — the instance pool
//! of R-ARCH-EXT-013, realized by [`crate::ExtensionHost`]'s live map plus [`live::LiveExtension`]'s
//! own `LiveInner` guard (single-thread-confined per `Store`, host parallelizes across extensions).
//! Every guest call is fault-contained: a trap, epoch
//! timeout, or OOM is mapped to a typed `ExtError` and surfaced — the host never crashes
//! (R-08-036).

pub mod caller_scoped;
pub mod engine;
pub mod epoch;
pub mod limits;
pub mod live;
pub mod model_calls;
pub mod overlay;
pub mod overlay_keys;
pub mod services;
pub mod store_state;
pub mod testkit;

pub use caller_scoped::CallerScopedServices;
pub use engine::{build_engine, build_engine_on_demand, build_engine_or_on_demand, map_wasm_error};
pub use epoch::EpochDriver;
pub use limits::StoreLimits;
pub use live::{
    GuestBashOperations, GuestModelRouter, GuestReentry, GuestRouteError, LiveExtension, WasmTool,
};
pub use model_calls::{ModelCall, ModelCallOptions, ModelCallVerb, ModelStreams};
pub use overlay::{
    CustomOption, CustomSpec, InteractiveOverlay, OverlayColor, OverlayKey, OverlayKeyCode,
    OverlayLine, OverlayMouse, OverlayMouseOutcome, OverlayOptions, OverlayOutcome, OverlaySpan,
    SpecOverlay, ThemeRole,
};
pub use overlay_keys::{KeySpec, key_ids, parse_user_bindings, read_user_bindings};
pub use services::{
    CannedResponses, ChildAgent, ChildAgentEnd, ChildAgentEvent, ChildAgentSink, ControlOp,
    DENIED_EXEC, DENIED_MODEL_CALLS, DENIED_NET, DENIED_UI, DenyServices, DialogOptions,
    DialogToolCall, ElicitReply, ElicitRequest, ExecOutput, FsCaps, GuestState, HostServices,
    HostServicesSlot, HttpRequest, HttpResponse, HttpStreamResponse, HumanInteractionGuard,
    HumanInteractionLock, InjectOutcome, NestedImportRefusal, NotifyKind, OAuthEvent,
    ProcSpawnSpec, ProviderReduction, RecordingServices, SharedBus, StandaloneCompletion,
    StandaloneCompletionRefusal, UiChrome, WidgetEffect, WidgetPlacement,
};
pub use store_state::HostState;
