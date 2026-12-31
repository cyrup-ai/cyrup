//! Provider selection seam (arch-11 §1, §3.6 note).
//!
//! Resolves a `(provider, model, apiKey)` triple to the owning [`Provider`] exactly as Pi's
//! `resolveCliModel` does (`packages/coding-agent/src/core/model-resolver.ts:385` @v0.83.0, called
//! from `packages/coding-agent/src/main.ts:423-429`): an explicit `--provider` wins, else the `provider/...`
//! prefix on `--model`, else — when nothing else in startup upgrades it — the zero-model
//! [`UnconfiguredProvider`]. A `--api-key` is installed as a runtime credential for the resolved
//! provider (Pi `options.apiKey`); any explicit provider is looked up in the registry. There is
//! intentionally NO silent fallback: a prefix that is not a known provider is a clear error listing
//! the providers that ARE available.
//!
//! **PROV-052.** This used to return the scripted `FauxProvider` for the no-flag case, so a bare
//! credential-less `cyrup -p hi` answered `No more faux responses queued`. pi does not have a
//! faux fallback at all: `faux.ts` is exported from the `pi-ai` package for tests, is absent from
//! `providers/all.ts`, is not a `KnownProvider`, and `git grep faux v0.83.0 --
//! packages/coding-agent/src/` matches zero files. With no credential pi's `getAvailable()` is
//! empty, `findInitialModel` returns `{model: undefined}` at its step 5
//! (`packages/coding-agent/src/core/model-resolver.ts:650-651`) and
//! `packages/coding-agent/src/main.ts:852-855` prints `formatNoModelsAvailableMessage()` to stderr
//! and exits 1 for every mode EXCEPT `interactive`. The empty catalog of [`UnconfiguredProvider`]
//! reproduces that, mode gating included: `resolve_model` turns it into `model: None` + the
//! `modelFallbackMessage` banner (`cyrup-session-svc/src/builder.rs:1601-1612`, pi
//! `sdk.ts:216-218`), and the hard stop lives one tier up on the built session — `main.rs`'s rpc
//! (`:741-745`) and print/json (`:862-866`) arms check `session.model().is_none()` and return
//! `no_models_available()`, while the interactive arm (`:552`) deliberately does not, so a
//! credential-less first run still gets a TUI to type `/login` into (SEAM-075). See
//! `cyrup_provider::unconfigured`'s module docs.
//!
//! **The registry every function here reads is the COMPOSED one** — the built-ins
//! (`cyrup_provider::all_providers`, the 1:1 port of Pi `providers/all.ts`) with
//! `<agent_dir>/models.json` layered over them. Pi has exactly one registry and it is the composed
//! one (`ModelRuntime.rebuildProviders`,
//! `packages/coding-agent/src/core/model-runtime.ts:226-231`); reaching for
//! `cyrup_provider::default_models` directly here would read a registry Pi does not have, and a
//! provider declared only in `models.json` would be unlaunchable, unlistable and unselectable.
//! Hence every entry point takes the loaded [`ModelFile`]; pass `&ModelFile::default()` when there
//! is deliberately no user config in play.

use std::sync::{Arc, LazyLock};

use cyrup_config::ModelFile;
use cyrup_config::models_store::FileModelsStore;
use cyrup_config::policy::NetworkPolicy;
use cyrup_provider::unconfigured::UnconfiguredProvider;
use cyrup_provider::{
    CatalogOverlay, CatalogOverlaySlot, CreateModelsOptions, Credential, InMemoryCredentialStore,
    ModelCatalogService, Models, ModelsStore, Provider, RefreshOptions, RemoteCatalog,
};
use cyrup_sdk::core::ProviderId;

/// The process-wide runtime model-catalog overlay (DRIFT-007 + XAI_3).
///
/// An empty slot — the value at process start and after any failure — means "embedded catalogs
/// only", which is exactly the pre-DRIFT-007 behavior. `CatalogOverlaySlot` rather than a bare
/// `RwLock<Option<..>>` because it is now the SAME type
/// [`AgentSessionServices::catalog_overlay`](cyrup_session_svc::AgentSessionServices) reads through
/// — [`model_catalog_service`] hands out THIS slot, so a session built with it installs into and
/// reads from the identical place every trigger below does. Every registry build here is already
/// constructed fresh per call ([`composed_registry`]), so the next read simply picks up a fresher
/// install with no live mutation and no lock on the streaming path.
static CATALOG_OVERLAY: LazyLock<Arc<CatalogOverlaySlot>> =
    LazyLock::new(|| Arc::new(CatalogOverlaySlot::new()));

fn active_catalog_overlay() -> Option<Arc<CatalogOverlay>> {
    // Poison-safe by construction — `CatalogOverlaySlot::load` degrades to "no overlay", never a
    // panic, never fewer models than embedded (R-00-009).
    CATALOG_OVERLAY.load()
}

/// The disk-backed remote catalog: `<agent_dir>/models-store.json` behind the pi.dev fetcher, with
/// the built-in manifest stamp installed so the staleness guard can discard an overlay that is not
/// newer than the compiled-in catalogs.
fn remote_catalog(dirs: &cyrup_config::ConfigDirs) -> Arc<RemoteCatalog> {
    let store: Arc<dyn ModelsStore> = Arc::new(FileModelsStore::for_dirs(dirs));
    Arc::new(
        RemoteCatalog::new(store)
            .with_local_generated_at(cyrup_provider::builtin_model_data_generated_at())
            .with_local_generated_at_by_provider(
                cyrup_provider::builtin_model_data_generated_at_by_provider(),
            ),
    )
}

fn all_provider_ids() -> Vec<String> {
    cyrup_provider::all_providers()
        .iter()
        .map(|p| p.id().as_str().to_string())
        .collect()
}

/// The providers whose catalogs are fetched from pi.dev — every configured built-in EXCEPT
/// `radius` (PROV-014).
///
/// Pi wraps each built-in in `withRemoteCatalog` with one exclusion:
/// `provider.id === "radius" ? provider : withRemoteCatalog(provider, …)`
/// (`packages/coding-agent/src/core/model-runtime.ts:183-189` @v0.84.4). Radius's store entry is
/// owned by its OWN refresh (the gateway's `/v1/config`, `cyrup_provider::RadiusProvider`), and
/// the pi.dev route has no catalog for it: the `404` branch would rewrite the entry's
/// `lastModified` to `0` and the overlay loader's staleness guard would then discard the gateway
/// catalog on the next start. The exclusion is applied to the FETCH list only; `load_overlay`
/// still reads the radius entry back, which is the restore half of `radius.ts:36-48`.
pub fn pi_dev_catalog_providers(configured: &[String]) -> Vec<String> {
    configured
        .iter()
        .filter(|id| id.as_str() != cyrup_provider::RADIUS_PROVIDER_ID)
        .cloned()
        .collect()
}

/// **Phase 1 of the runtime model catalog (DRIFT-007) — disk only, awaited, no network.**
///
/// `<agent_dir>/models-store.json` is loaded and installed, so the composed registry immediately
/// reflects the catalogs the last run fetched — including when this run is offline. This is Pi's
/// cache-only restore, `await modelRuntime.refresh({ allowNetwork: false })`
/// (`packages/coding-agent/src/core/agent-session-services.ts:180`), which runs inside
/// `createAgentSessionRuntime`.
///
/// **Call-site ordering is load-bearing.** Pi performs this restore during runtime CREATION
/// (`packages/coding-agent/src/main.ts:793`), which is upstream of the `--list-models` exit at
/// `main.ts:812-816`. So `pi --list-models` renders the persisted pi.dev overlay. cyrup must call
/// this before its own
/// `--list-models` early return for the same reason — that listing is the one entry point that
/// never reaches the rest of startup. It is awaited because it is a single small local file read;
/// it performs no network I/O of any kind, so awaiting it cannot block on a remote host.
pub async fn restore_model_catalog(dirs: &cyrup_config::ConfigDirs) {
    let catalog = remote_catalog(dirs);
    let all_ids = all_provider_ids();
    // CACHE_ONLY never fetches, so nothing is in the fetch list — this reads the store, never the
    // network, exactly as the disk-only restore this replaces did.
    let _ = cyrup_provider::catalog_refresh::refresh_and_install(
        &catalog,
        &[],
        &all_ids,
        RefreshOptions::CACHE_ONLY,
        &CATALOG_OVERLAY,
    )
    .await;
}

/// **The modes that are allowed to touch the network for catalogs — and only those.**
///
/// Pi has exactly TWO catalog-refresh triggers and neither of them is a scripted run:
///
/// - RPC: `packages/coding-agent/src/main.ts:863-866` — `if (!offlineMode && appMode === "rpc") { void modelRuntime.refresh() }`,
///   guarded on the mode by name.
/// - Interactive: `interactive-mode.ts` `run()` — `if (!process.env.PI_OFFLINE) { void
///   this.session.modelRuntime.refresh()… }`, reached only from the interactive front-end.
///
/// Runtime CREATION never fetches: every `ModelRuntime.create` call in `coding-agent` passes
/// `allowModelNetwork: false` (`packages/coding-agent/src/main.ts:158`,
/// `packages/coding-agent/src/package-manager-cli.ts:401`) and
/// `packages/coding-agent/src/core/model-runtime.ts:163`
/// computes `refreshFromNetwork = runtime.modelNetworkEnabled && options.allowModelNetwork === true`.
/// So `pi -p "…"` and pi's JSON output mode issue no catalog request at all.
///
/// cyrup must land in the same place. A one-shot `cyrup -p "…"` or `--mode json` is the scripted /
/// CI path; silently adding an outbound `https://pi.dev` request to it would be a network trigger
/// upstream does not have. The catalog data those runs read is the persisted overlay restored by
/// [`restore_model_catalog`], which is disk-only.
///
/// [CYRUP-DELTA] ACP refreshes too: an editor's chat is as interactive as the terminal's, and its
/// model list came from whatever the last terminal start had fetched.
pub fn mode_refreshes_catalogs(mode: cyrup_config::trust::AppMode) -> bool {
    use cyrup_config::trust::AppMode;
    matches!(mode, AppMode::Rpc | AppMode::Interactive | AppMode::Acp)
}

/// **Phase 2 of the runtime model catalog (DRIFT-007) — fire and forget.**
///
/// When the mode is one Pi refreshes in ([`mode_refreshes_catalogs`]) AND
/// [`NetworkPolicy::allow_model_catalog_refresh`] permits it, a DETACHED task revalidates the
/// catalogs against pi.dev and re-installs the overlay if anything changed. This is Pi's post-init
/// trigger (`main.ts:863-866`, `interactive-mode.ts` `run()`), moved off `ModelRuntime.create` by pi
/// commit `c889eb88` precisely so that startup never blocks on it. Nothing awaits the task and every
/// error is swallowed: the worst case is the embedded catalogs.
///
/// Like Pi's, this is deliberately NOT reached by a `--list-models` run: upstream's trigger is
/// downstream of the `main.ts:812-816` listing exit, so a listing issues no request. Keeping this call
/// at its post-startup-UI site preserves that.
///
/// `configured_providers` restricts the fetch to providers the user has actually configured, exactly
/// as Pi's `Models.refresh` does by bailing when `resolveRefreshCredential` yields nothing
/// (`packages/ai/src/models.ts:296` — `if (!credential) return;`). Without it a bare `cyrup` would
/// fan out one request per built-in provider on
/// every start.
pub fn spawn_model_catalog_refresh(
    dirs: &cyrup_config::ConfigDirs,
    policy: NetworkPolicy,
    mode: cyrup_config::trust::AppMode,
    configured_providers: Vec<String>,
) {
    spawn_model_catalog_refresh_with(remote_catalog(dirs), policy, mode, configured_providers);
}

/// [`spawn_model_catalog_refresh`] over an injected [`RemoteCatalog`].
///
/// The base URL is the only transport seam this subsystem has (Pi's `catalogBaseUrl` option), so
/// this is what lets the mode/offline gating be proven against a loopback listener instead of
/// `https://pi.dev`. Returns the [`JoinHandle`](tokio::task::JoinHandle) when a task was actually
/// spawned and `None` when the gate declined — a test can then await the task rather than sleep,
/// and can assert the gate fired without waiting on a socket that will never be opened.
pub fn spawn_model_catalog_refresh_with(
    catalog: Arc<RemoteCatalog>,
    policy: NetworkPolicy,
    mode: cyrup_config::trust::AppMode,
    configured_providers: Vec<String>,
) -> Option<tokio::task::JoinHandle<()>> {
    // Print/JSON stop here: Pi refreshes in rpc and interactive only, so a scripted run must issue
    // no request. Offline / `--offline` / `CYRUP_OFFLINE` stops here too. So does
    // having no configured provider: there is nothing whose catalog we are entitled to fetch.
    if !mode_refreshes_catalogs(mode)
        || !policy.allow_model_catalog_refresh()
        || configured_providers.is_empty()
    {
        return None;
    }
    let all_ids = all_provider_ids();
    let configured_providers = pi_dev_catalog_providers(&configured_providers);
    Some(tokio::spawn(async move {
        // Best-effort: per-provider errors are collected, not propagated, and are deliberately not
        // surfaced to the user — a catalog that could not be refreshed is simply the embedded one.
        let _errors = cyrup_provider::catalog_refresh::refresh_and_install(
            &catalog,
            &configured_providers,
            &all_ids,
            RefreshOptions::network(),
            &CATALOG_OVERLAY,
        )
        .await;
    }))
}

/// The 15-second budget `cyrup update --models` gives the whole refresh (Pi
/// `refreshModelCatalogs`'s `setTimeout(() => controller.abort(), 15_000)`,
/// `packages/coding-agent/src/package-manager-cli.ts:404`).
const MODELS_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// **`cyrup update --models`** — the FOREGROUND, forced catalog refresh (Pi `refreshModelCatalogs`,
/// `packages/coding-agent/src/package-manager-cli.ts:397-423` @v0.83.0, dispatched from `:726-735`).
///
/// This is the only entry point that is neither of the two background triggers
/// ([`restore_model_catalog`], [`spawn_model_catalog_refresh`]): the user asked for it, so it is
/// awaited, it bypasses the 4h freshness window (`force: true`, `:409` ⇒
/// [`RefreshOptions::forced`]), and — unlike the fire-and-forget path — every per-provider error is
/// REPORTED rather than swallowed (`:414-417`).
///
/// Three upstream details are load-bearing:
///
/// - **The whole refresh is bounded** by one 15s abort (`:403-404`), not a per-request timeout, and
///   an abort is an ERROR (`Model catalog refresh timed out.`, `:411-413`) rather than a silent
///   partial success.
/// - **Only providers with a resolvable credential are fetched.** Upstream never fans out over every
///   built-in: `Models.refresh` bails per provider at `packages/ai/src/models.ts:296` (`if
///   (!credential) return;`), so a fresh install with no `auth.json` issues zero requests and still
///   succeeds. Same predicate as `main.rs`'s background trigger — [`cyrup_config::AuthStore`].
/// - **No offline gate.** `refreshModelCatalogs` passes `allowNetwork: true` unconditionally
///   (`:407`) and `Models.refresh` has no `isOfflineModeEnabled()` check — that check exists only on
///   the PACKAGE update path (`package-manager.ts:1080`). An explicit `cyrup update --models` is a
///   request for the network, so [`NetworkPolicy`] is deliberately not consulted here.
///
/// The refreshed catalogs land in `<agent_dir>/models-store.json`, which is what
/// [`restore_model_catalog`] reads on every later run — including offline ones.
///
/// Returns `Err(message)` with the string the caller renders as pi's `Error: {message}`.
pub async fn refresh_model_catalogs(dirs: &cyrup_config::ConfigDirs) -> Result<(), String> {
    let auth = cyrup_config::AuthStore::at(dirs.agent_dir.join("auth.json"));
    let configured: Vec<String> = cyrup_provider::all_providers()
        .iter()
        .filter(|p| auth.has_auth(p.id(), None))
        .map(|p| p.id().as_str().to_string())
        .collect();
    refresh_model_catalogs_with(remote_catalog(dirs), configured).await
}

/// [`refresh_model_catalogs`] over an injected [`RemoteCatalog`] and provider set — the same
/// transport seam [`spawn_model_catalog_refresh_with`] exposes, and for the same reason: the base URL
/// is the only place this subsystem can be redirected (Pi's `catalogBaseUrl`), so the force flag, the
/// 15s bound and the error report can be proven against a loopback listener instead of
/// `https://pi.dev`. The credential-gated provider list is resolved by the caller because it is the
/// half that reads the real `auth.json` and the process environment.
pub async fn refresh_model_catalogs_with(
    catalog: Arc<RemoteCatalog>,
    configured: Vec<String>,
) -> Result<(), String> {
    let all_ids = all_provider_ids();
    let configured = pi_dev_catalog_providers(&configured);
    // The install half is now `refresh_and_install`'s (XAI_3) — the same fetch-then-reload-then-
    // install sequence [`restore_model_catalog`]/[`spawn_model_catalog_refresh_with`] run, sharing
    // this process's ONE overlay slot. The 15s bound still wraps the WHOLE sequence (Pi's own
    // `AbortController` scope, `:403-404`): a timeout drops the future mid-flight — including a
    // not-yet-reached install — so a timed-out run never installs a partial result, exactly as
    // today.
    let errors = match tokio::time::timeout(
        MODELS_REFRESH_TIMEOUT,
        cyrup_provider::catalog_refresh::refresh_and_install(
            &catalog,
            &configured,
            &all_ids,
            RefreshOptions::forced(),
            &CATALOG_OVERLAY,
        ),
    )
    .await
    {
        Ok(errors) => errors,
        // `if (result.aborted) throw new Error("Model catalog refresh timed out.")` (`:411-413`).
        Err(_elapsed) => return Err("Model catalog refresh timed out.".to_string()),
    };

    if !errors.is_empty() {
        // `Could not refresh model catalogs: ${details}` where `details` joins `${provider}:
        // ${error.message}` with `"; "` (`:415-417`).
        let details = errors
            .iter()
            .map(|(provider, err)| format!("{provider}: {err}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!("Could not refresh model catalogs: {details}"));
    }
    Ok(())
}

/// The shared catalog service every session the binary builds is handed (XAI_3), through
/// [`crate::session_launch::build_factory`] — its ONE caller.
///
/// **SEAM-170.** This had no caller: `build_factory` never wired a service, so the builder took
/// its no-service arm and gave each session a PRIVATE overlay slot loaded from disk at build, which
/// nothing ever reloaded — while the background refresh ([`spawn_model_catalog_refresh_with`]),
/// `cyrup update --models` and the binary's per-call resolves ([`select_provider`], so the swap
/// resolver an EXT-086 model call reaches) read THIS process's slot. pi has one runtime whose
/// remote catalog every reader shares (`withRemoteCatalog`, `core/model-runtime.ts:228-233`
/// @f1b2e77f5), so a model the background refresh found is listed and streamed at once. Handing
/// every session this service makes [`CATALOG_OVERLAY`] the session's
/// `AgentSessionServices::catalog_overlay`: one slot, every reader.
///
/// The network posture is the session's own `model_network_enabled` (pi `modelNetworkEnabled`,
/// the bin's `!(--offline || CYRUP_OFFLINE)`, which is exactly
/// [`NetworkPolicy::allow_model_catalog_refresh`]) gated on the mode
/// ([`mode_refreshes_catalogs`]). `cyrup-session-svc` deliberately has no `NetworkPolicy`
/// (`session-svc/src/builder.rs`), so it is resolved here.
///
/// It takes NO provider list: the credential-gated set is resolved per call by the session
/// (FINDING 4), so a `/login` during the session is picked up without rebuilding this. An offline
/// run gets a `CACHE_ONLY` service — `/model` still reloads the persisted overlay from disk and
/// reports a clean result, and never issues a request.
///
/// The slot is not reloaded per build: [`restore_model_catalog`] restores it from disk once, before
/// the first session exists (pi's cache-only `refresh({ allowNetwork: false })` at runtime
/// creation), and every install after that — the background refresh, `/model`, a post-`/login`
/// refresh — reloads the same store into the same slot, so a cwd-switch or fork rebuild already
/// holds the newest overlay this process has seen.
pub fn model_catalog_service(
    dirs: &cyrup_config::ConfigDirs,
    mode: cyrup_config::trust::AppMode,
    model_network_enabled: bool,
) -> Arc<ModelCatalogService> {
    let catalog = remote_catalog(dirs);
    let options = if mode_refreshes_catalogs(mode) && model_network_enabled {
        RefreshOptions::network()
    } else {
        RefreshOptions::CACHE_ONLY
    };
    Arc::new(
        ModelCatalogService::new(catalog, Arc::clone(&CATALOG_OVERLAY))
            .with_overlay_providers(all_provider_ids())
            .with_options(options),
    )
}

/// The process's catalog overlay slot, for the tests that prove a session reads it (SEAM-170).
#[cfg(test)]
pub(crate) fn process_catalog_overlay() -> Arc<CatalogOverlaySlot> {
    Arc::clone(&CATALOG_OVERLAY)
}

/// The composed registry (built-ins + `models.json`) over an optional runtime `--api-key`
/// credential. Composition errors are the caller's to surface —
/// [`models_json_composition_errors`] is the once-at-startup view.
fn composed_registry(
    models_json: &ModelFile,
    api_key: Option<&str>,
    provider_id: Option<&str>,
    credentials: Option<Arc<dyn cyrup_provider::CredentialStore>>,
) -> (Models, Vec<String>) {
    // Install the runtime `--api-key` as a credential for the resolved provider so the provider
    // streams with it (Pi threads `apiKey` into the auth context). Absent a key the providers read
    // `credentials` (the session's `auth.json`, so a `/login` credential streams), and the
    // env-backed default auth resolves the key at stream time when nothing is stored.
    let credentials = match (api_key, provider_id) {
        (Some(key), Some(id)) => {
            let store = InMemoryCredentialStore::new()
                .with_credential(ProviderId::from(id), Credential::api_key(key));
            Some(Arc::new(store) as Arc<dyn cyrup_provider::CredentialStore>)
        }
        _ => credentials,
    };
    cyrup_config::compose_provider_registry(
        models_json,
        CreateModelsOptions {
            credentials,
            auth_context: None,
            // The runtime pi.dev overlay (DRIFT-007), applied UNDER `models.json`: a user's explicit
            // config still wins, and the embedded catalogs still floor the result.
            catalog_overlay: active_catalog_overlay(),
        },
    )
}

/// The composed registry over an EXPLICIT credential store — the shape a caller that must resolve
/// request auth for a model needs (Pi `ModelRuntime.create({ allowModelNetwork: false })` followed
/// by `modelRuntime.getAuth(model, …)`, `packages/coding-agent/src/core/model-runtime.ts:376-384`).
///
/// [`composed_registry`] can only seed a single runtime `--api-key`; the credential-print surface
/// (`cyrup auth print-api-key`) must instead present every credential persisted in `auth.json` so
/// [`cyrup_provider::Models::get_auth_with`] resolves the same way a real request would. Composition
/// errors are dropped here for the same reason Pi's credential-print path drops them: they are a
/// once-at-startup concern ([`models_json_composition_errors`]), not part of the printed value.
pub fn registry_with_credentials(
    models_json: &ModelFile,
    credentials: Arc<dyn cyrup_provider::CredentialStore>,
) -> Models {
    let (models, _errors) = cyrup_config::compose_provider_registry(
        models_json,
        CreateModelsOptions {
            credentials: Some(credentials),
            auth_context: None,
            catalog_overlay: active_catalog_overlay(),
        },
    );
    models
}

/// Every model across ALL built-in providers — the faithful data source for `--list-models` (Pi
/// `modelRuntime.getAvailable()`, `packages/coding-agent/src/cli/list-models.ts:35`). Independent
/// of `--provider`/`--model`: Pi's `listModels` always enumerates the full multi-provider
/// registry (`providers/all.ts`), never just
/// the session's selected provider. Neither the scripted `faux` double nor the zero-model
/// [`UnconfiguredProvider`] appears here: pi's `faux.ts` is absent from `providers/all.ts`, and the
/// unconfigured stand-in is a cyrup run-time placeholder, not a catalog entry (PROV-052).
pub fn all_available_models(models_json: &ModelFile) -> Vec<cyrup_provider::Model> {
    let (models, _errors) = composed_registry(models_json, None, None, None);
    models.get_models(None)
}

/// The **auth-configured** subset of [`all_available_models`] — Pi `modelRuntime.getAvailable()`
/// (`packages/ai/src/models.ts:394-405` @v0.83.0, `:522-538` @v0.84.1), whose interface comment is
/// unambiguous (`models.ts:152-153`): *"Return models whose providers have complete auth
/// configuration."*
///
/// ```text
/// return checks.flatMap(({ provider, credential, auth }) => {
///     if (!auth) return [];
///     return provider.filterModels?.(models, credential) ?? models;
/// });
/// ```
///
/// This is what `--list-models` must enumerate (`cli/list-models.ts:35` @v0.83.0, `:39` @v0.84.1),
/// and what makes its empty branch — pi's `formatNoModelsAvailableMessage()` at `list-models.ts:
/// 37-40` — reachable on a fresh install. [`all_available_models`] is pi's `getModels()`, i.e. the
/// whole compiled catalog, which is a different question. SEAM-020.
///
/// `has_configured_auth` is the same predicate [`default_launch_model`] already consumes (pi step 4's
/// `hasConfiguredAuth`, `model-resolver.ts:633-648`), so the listing and the launch answer "which
/// provider can I actually use?" identically. The per-provider `filterModels` narrowing has no cyrup
/// counterpart yet and is a no-op here.
///
/// **Test-only since SEAM-135.** `--list-models` now lists the BUILT session's registry
/// (`actions.rs`, `AgentSession::configured_model_catalog`), which sees extension-registered
/// providers this cannot; this function's one remaining caller is the regression test that pins
/// the two listings equal for a stored-credential provider (`tests/list_models_session.rs`). It is
/// compiled for tests only so no production path can drift back onto the narrower registry
/// (found caller-less in production by the SEAM-170 enumeration).
#[cfg(test)]
pub(crate) fn available_models(
    models_json: &ModelFile,
    has_configured_auth: &dyn Fn(&cyrup_provider::Model) -> bool,
) -> Vec<cyrup_provider::Model> {
    all_available_models(models_json)
        .into_iter()
        .filter(|m| has_configured_auth(m))
        .collect()
}

/// The one-shot composition report for `<agent_dir>/models.json`: the messages a caller should print
/// once at startup (Pi's `ModelRuntime.compositionErrors` —
/// `packages/coding-agent/src/core/model-runtime.ts:103` declares the map, `:220` fills it, and
/// `getError()` at `:336-344` renders it). Empty when the
/// file is absent or every provider block composes.
pub fn models_json_composition_errors(models_json: &ModelFile) -> Vec<String> {
    let (_models, errors) = composed_registry(models_json, None, None, None);
    errors
}

/// Resolve the launch `(provider_id, "provider/model_id")` for the **no-`--provider`/no-`--model`**
/// default path, by Pi's `findInitialModel` precedence
/// (`packages/coding-agent/src/core/model-resolver.ts:621-648` @v0.83.0, steps 3-4):
///
/// 1. the saved settings default `(defaultProvider, defaultModelId)` when it resolves in the full
///    registry (Pi step 3, `model-resolver.ts:621-631`, `modelRuntime.getModel` +
///    `hasConfiguredAuth`), else
/// 2. the first *configured* provider's curated default model (Pi step 4, `model-resolver.ts:633-648`:
///    `getAvailable()` scanned against `defaultModelPerProvider`), else the first available model.
///
/// Returns `Some((provider_id, pattern))` for a REAL configured provider so the caller launches on it
/// (footer shows e.g. `together/moonshotai/Kimi-K2.6`), or `None` when NOTHING is configured — in
/// which case the caller keeps the zero-model [`UnconfiguredProvider`], the session builds
/// modelless with pi's `modelFallbackMessage` banner, and the non-interactive modes then stop with
/// `formatNoModelsAvailableMessage()` (Pi `findInitialModel` step 5, model-resolver.ts:650-651 ⇒
/// the mode-gated `main.ts:852-855`). `has_configured_auth` mirrors Pi `modelRegistry`'s check (a
/// provider with a stored credential / known env var such as `TOGETHER_API_KEY` / runtime `--api-key`).
pub fn default_launch_model(
    default_provider: Option<&str>,
    default_model_id: Option<&str>,
    has_configured_auth: &dyn Fn(&cyrup_provider::Model) -> bool,
    models_json: &ModelFile,
) -> Option<(String, String)> {
    let all = all_available_models(models_json);
    let available: Vec<cyrup_provider::Model> = all
        .iter()
        .filter(|m| has_configured_auth(m))
        .cloned()
        .collect();
    // No `--provider`/`--model`, no `--models` scope, fresh (non-continuing) session: Pi's step-1/2
    // (CLI args / scoped) are inert, so this exercises steps 3-5 exactly.
    let result = cyrup_config::find_initial_model(
        None,
        None,
        &[],
        false,
        default_provider,
        default_model_id,
        None,
        &all,
        &available,
        has_configured_auth,
    );
    result.model.map(|m| {
        let provider = m.provider.as_str().to_string();
        let pattern = format!("{}/{}", provider, m.id.as_str());
        (provider, pattern)
    })
}

/// A [`cyrup_session_svc::ProviderResolver`] backed by [`select_provider`]: rebuilds the owning
/// built-in provider — installing its env-backed credentials — for a target provider id. Wired into
/// the session so a `/model` selection that targets a DIFFERENT provider than the current one swaps
/// the owning provider live (Pi model+provider switch —
/// `packages/coding-agent/src/modes/interactive/components/model-selector.ts:354-359`, whose
/// `handleSelect` calls `setDefaultModelAndProvider(model.provider, model.id)` then the session's
/// select callback). The provider's
/// key resolves at stream time from the session's credential store (a `/login` credential), else
/// the environment (e.g. `TOGETHER_API_KEY`), matching Pi.
pub struct BuiltinProviderResolver {
    models_json: Arc<ModelFile>,
    credentials: Arc<dyn cyrup_provider::CredentialStore>,
}

impl BuiltinProviderResolver {
    /// Bind the resolver to the session's loaded `models.json` so an in-session `/model` selection
    /// of a user-declared provider swaps onto the COMPOSED provider, not a built-in that does not
    /// exist (Pi resolves every `setModel` against the one composed registry), and to the
    /// session's `credentials` ([`cyrup_config::login::runtime_credentials`]) so the swapped-in
    /// provider streams with what `/login` stored.
    pub fn new(
        models_json: Arc<ModelFile>,
        credentials: Arc<dyn cyrup_provider::CredentialStore>,
    ) -> Self {
        Self {
            models_json,
            credentials,
        }
    }
}

impl cyrup_session_svc::ProviderResolver for BuiltinProviderResolver {
    fn resolve(&self, provider_id: &str) -> Result<Arc<dyn Provider>, String> {
        select_provider(
            Some(provider_id),
            None,
            None,
            &self.models_json,
            Some(self.credentials.clone()),
        )
        .map_err(|e| e.to_string())
    }

    /// SEAM-168 — `select_provider` is the composition of the built-ins, the pi.dev overlay and
    /// `models.json` over the session's credentials, the same one the session composes itself; so
    /// is the launch provider `main` hands the session (`select_launch_provider`). The session
    /// therefore builds these itself and rebuilds them when the overlay moves, as pi's one provider
    /// per id reads its remote catalog live (`core/model-runtime.ts:228-233` @f1b2e77f5). Without
    /// this the provider a session streams through was the overlay as it stood at selection.
    fn resolves_builtins(&self) -> bool {
        true
    }
}

/// The provider id a model pattern addresses, if it carries an explicit `provider/...` prefix.
fn provider_prefix(model_pattern: Option<&str>) -> Option<&str> {
    let pattern = model_pattern?;
    let (prefix, _) = pattern.split_once('/')?;
    if prefix.is_empty() {
        None
    } else {
        Some(prefix)
    }
}

/// The resolved provider id (Pi `resolveCliModel` precedence): explicit `--provider`, else the
/// `--model` prefix, else `None` (⇒ the zero-model [`UnconfiguredProvider`]).
fn resolve_provider_id<'a>(
    provider_override: Option<&'a str>,
    model_pattern: Option<&'a str>,
) -> Option<&'a str> {
    provider_override
        .filter(|s| !s.is_empty())
        .or_else(|| provider_prefix(model_pattern))
}

/// Resolve a [`Provider`] for the requested `(provider, model, apiKey)` triple.
///
/// - No explicit provider/prefix ⇒ the zero-model [`UnconfiguredProvider`]. Startup may still
///   upgrade this to a real configured provider (`main.rs`'s `default_launch_model` block, Pi
///   `findInitialModel` steps 3-4); when it does not, the empty catalog resolves to `model: None`
///   plus Pi's `modelFallbackMessage` banner (`cyrup-session-svc/src/builder.rs:1601-1612`, pi
///   `sdk.ts:216-218`), and the MODE-gated stop in `main.rs` (rpc `:741-745`, print/json
///   `:862-866`) turns that into `formatNoModelsAvailableMessage()` + exit 1 for the
///   non-interactive modes only (`packages/coding-agent/src/main.ts:852-855`). PROV-052 — this arm
///   used to hand back the scripted `FauxProvider`.
/// - Any explicit provider ⇒ looked up in the built-in registry (Pi `providers/all.ts`), with
///   `api_key` installed as a runtime credential when present (Pi `options.apiKey`), else reading
///   `credentials` — pass the session's store ([`cyrup_config::login::runtime_credentials`]): with
///   `None` the provider sees an empty store and only an env key can configure it, so a `/login`
///   credential never streams.
/// - A provider that is not a built-in ⇒ a clear error listing the available built-ins. `faux` is
///   deliberately NOT among them: Pi's own scripted provider is not in `providers/all.ts` either
///   and is unreachable from its CLI.
pub fn select_provider(
    provider_override: Option<&str>,
    model_pattern: Option<&str>,
    api_key: Option<&str>,
    models_json: &ModelFile,
    credentials: Option<Arc<dyn cyrup_provider::CredentialStore>>,
) -> anyhow::Result<Arc<dyn Provider>> {
    match resolve_provider_id(provider_override, model_pattern) {
        None => Ok(Arc::new(UnconfiguredProvider::new())),
        // PROV-052 — TEST-ONLY, and compiled out of every normal build. `faux` is not a provider a
        // shipped binary can select: pi's own `faux.ts` is absent from `providers/all.ts`, is not a
        // `KnownProvider`, and is referenced by zero files under `packages/coding-agent/src/`
        // @v0.83.0. The feature is enabled solely by this package's self-dev-dependency (Cargo.toml),
        // so `cargo tree -p cyrup -e features --edges normal` carries no `faux` and this arm does not
        // exist in `cargo build`/`--release`/`cargo install`. It exists so the integration tests that
        // spawn `CARGO_BIN_EXE_cyrup` can still script an offline turn end-to-end.
        #[cfg(feature = "faux")]
        Some("faux") => Ok(Arc::new(cyrup_provider::faux::FauxProvider::new())),
        Some(id) => {
            let (models, _errors) = composed_registry(models_json, api_key, Some(id), credentials);
            match models.get_provider(id) {
                Some(provider) => Ok(provider),
                None => {
                    let mut available: Vec<String> = models
                        .get_providers()
                        .iter()
                        .map(|p| p.id().as_str().to_string())
                        .collect();
                    available.sort();
                    Err(UnknownProvider {
                        id: id.to_string(),
                        available: available.join(", "),
                    }
                    .into())
                }
            }
        }
    }
}

/// [`select_provider`]'s refusal of a provider id nothing declares. A type of its own, so the launch
/// path can tell THIS refusal (an extension may still register the id) from any other selection
/// failure, which it must never defer.
#[derive(Debug)]
pub struct UnknownProvider {
    /// The id the launch named.
    pub id: String,
    /// The known providers, sorted and comma separated.
    pub available: String,
}

impl std::fmt::Display for UnknownProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "model targets provider '{}', which is not a known provider. \
             Available providers: {}. \
             (Declare a custom one under \"providers\" in <agent-dir>/models.json; \
             there is intentionally no silent fallback.)",
            self.id, self.available
        )
    }
}

impl std::error::Error for UnknownProvider {}

/// The provider id a launch names: an explicit `--provider`, else the `provider/` prefix of
/// `--model` (Pi `resolveCliModel`'s precedence), or `None` when neither is given.
pub fn requested_provider_id<'a>(
    provider_override: Option<&'a str>,
    model_pattern: Option<&'a str>,
) -> Option<&'a str> {
    resolve_provider_id(provider_override, model_pattern)
}

/// [`select_provider`] for the launch path, which may NAME a provider only an extension registers.
///
/// **Architectural gap, not a language or host constraint (ledger: EXT-027).** pi has no such step:
/// its runtime holds the extension providers before `--model` is resolved (`main.ts:468-479`), so
/// there is nothing to defer. cyrup builds a session around ONE provider the caller picks before it
/// loads any extension (`main.rs`), so the resolution moves into the session builder. The result is
/// the same resolution, later, until a session holds every provider at once as pi's runtime does.
///
/// pi resolves `--provider`/`--model` after the extensions loaded and their providers are
/// registered (`buildSessionOptions`, `main.ts:468-479`, after `createAgentSessionServices`,
/// `core/agent-session-services.ts:190-206` @v0.99.2-17), so `--model llama.cpp/qwen3` is valid
/// with the built-in llama.cpp extension, which registers that provider. cyrup selects its provider
/// before any extension is loaded, so a provider id that no built-in and no `models.json` block
/// declares is not an error HERE when a `--model` is given: the zero-model
/// [`UnconfiguredProvider`] stands in, the second element is `true`, and the session builder
/// resolves the pattern once the extension providers exist
/// (`SessionBuilder::build`, step 3b) — failing it with the same unknown-provider message when
/// nothing registered the id. With no `--model` there is nothing to resolve later, so the
/// original error stands.
///
/// ONLY the unknown-provider refusal ([`UnknownProvider`]) is deferred: any other selection failure
/// is returned as it is, with its own message, whether or not a `--model` is given.
///
/// The `bool` is whether the choice was left to the session.
pub fn select_launch_provider(
    provider_override: Option<&str>,
    model_pattern: Option<&str>,
    api_key: Option<&str>,
    models_json: &ModelFile,
    credentials: Option<Arc<dyn cyrup_provider::CredentialStore>>,
) -> anyhow::Result<(Arc<dyn Provider>, bool)> {
    match select_provider(
        provider_override,
        model_pattern,
        api_key,
        models_json,
        credentials,
    ) {
        Ok(provider) => Ok((provider, false)),
        Err(error) if model_pattern.is_some() && error.is::<UnknownProvider>() => {
            Ok((Arc::new(UnconfiguredProvider::new()), true))
        }
        Err(error) => Err(error),
    }
}

/// The `--model` pattern a deferred launch hands the session: an explicit `--provider` that the
/// pattern does not already carry is folded in as its `provider/` prefix, because the session
/// resolves the pattern against every extension provider's catalog and has no `--provider` to
/// narrow it (Pi `resolveCliModel` strips a matching prefix and otherwise uses `provider` as given,
/// `model-resolver.ts:475-501`).
pub fn qualify_deferred_pattern(provider_override: Option<&str>, pattern: &str) -> String {
    match provider_override.filter(|provider| !provider.is_empty()) {
        Some(provider)
            if !pattern
                .to_ascii_lowercase()
                .starts_with(&format!("{}/", provider.to_ascii_lowercase())) =>
        {
            format!("{provider}/{pattern}")
        }
        _ => pattern.to_string(),
    }
}

/// How long the startup refresh of the extension providers' catalogs may run before it is aborted:
/// pi's `setTimeout(() => controller.abort(), 15_000)` at both of its trigger sites
/// (`main.ts:933`, `interactive-mode.ts:1119`).
const EXTENSION_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// **The startup refresh of the extension providers' catalogs — fire and forget.**
///
/// pi's `void modelRuntime.refresh()` refreshes EVERY provider of its one registry, an
/// extension's included, in the same two mode-gated places [`spawn_model_catalog_refresh`] mirrors
/// for the pi.dev catalogs: rpc, after the runtime exists (`main.ts:931-936`), and interactive, once
/// its UI is up (`interactive-mode.ts:1115-1126`). The session's own restore already ran, cache
/// only, when it was built; this is the network half, so a configured llama.cpp server's catalog is
/// current by the time a person looks at `/model`. cyrup keeps the extension providers in the
/// session's [`cyrup_session_svc::GuestProviderRegistry`], which is what this refreshes, so the
/// gate is the one [`spawn_model_catalog_refresh_with`] applies: [`mode_refreshes_catalogs`] and
/// [`NetworkPolicy::allow_model_catalog_refresh`]. Nothing is awaited and every failure is dropped,
/// as upstream's `.catch(() => {})`: the worst case is the catalog the cache held.
///
/// Returns the task's handle when one was spawned and `None` when the gate declined, so a test can
/// await it rather than sleep.
pub fn spawn_extension_provider_refresh(
    providers: Arc<cyrup_session_svc::GuestProviderRegistry>,
    policy: NetworkPolicy,
    mode: cyrup_config::trust::AppMode,
) -> Option<tokio::task::JoinHandle<()>> {
    if !mode_refreshes_catalogs(mode) || !policy.allow_model_catalog_refresh() {
        return None;
    }
    Some(tokio::spawn(async move {
        let cancel = cyrup_sdk::core::CancelToken::new();
        let refresh = providers.refresh_all(cancel.clone());
        tokio::pin!(refresh);
        tokio::select! {
            _ = &mut refresh => {}
            () = tokio::time::sleep(EXTENSION_REFRESH_TIMEOUT) => {
                // The abort: the engine stops at its next checkpoint and reports nothing.
                cancel.cancel();
                let _ = refresh.await;
            }
        }
    }))
}

/// The Pi `resolveCliModel` **unknown-model diagnostic**
/// (`packages/coding-agent/src/core/model-resolver.ts:520-544` @v0.83.0 — the `if (provider)`
/// custom-id fallback block, whose warning string is composed at `:543-544`): when a
/// `--model` targets a *known* provider (explicit `--provider`, or a `provider/…` prefix that is a
/// built-in) but no catalog model matches the requested id, Pi still builds a custom-id model and
/// **warns** `Model "<pattern>" not found for provider "<provider>". Using custom model id.`. Returns
/// that warning string, or `None` when the model resolves (or the provider can't be determined — an
/// *unknown* provider is a hard error raised earlier by [`select_provider`], not a warning).
///
/// Matching is case-insensitive and lenient (exact id, full `provider/id`, or an id substring) so it
/// never false-warns on a resolvable model — e.g. `together/moonshotai/kimi-k2.6` matches the
/// catalog's `moonshotai/Kimi-K2.6`.
pub fn unknown_model_warning(
    provider_override: Option<&str>,
    model_pattern: Option<&str>,
    catalog: &[cyrup_provider::Model],
) -> Option<String> {
    let pattern = model_pattern?;
    let known = |name: &str| {
        catalog
            .iter()
            .find(|m| m.provider.as_str().eq_ignore_ascii_case(name))
            .map(|m| m.provider.as_str().to_string())
    };

    // Determine the (canonical) provider + the provider-stripped pattern, exactly as Pi does.
    let (provider, rest) = match provider_override.filter(|s| !s.is_empty()) {
        Some(p) => {
            let canonical = known(p)?; // an unknown explicit provider is select_provider's error
            let prefix = format!("{canonical}/");
            let rest = if pattern
                .to_ascii_lowercase()
                .starts_with(&prefix.to_ascii_lowercase())
            {
                pattern[prefix.len()..].to_string()
            } else {
                pattern.to_string()
            };
            (canonical, rest)
        }
        None => {
            // Infer from a `provider/…` prefix; a non-provider prefix has no provider to diagnose — no warn.
            let (prefix, after) = pattern.split_once('/')?;
            (known(prefix)?, after.to_string())
        }
    };

    // Drop a trailing `:level` so the displayed pattern matches Pi's `fallbackPattern`.
    let (base, _level) = crate::cli::split_model_level(&rest);
    if base.is_empty() {
        return None;
    }
    let base_lc = base.to_ascii_lowercase();
    let found = catalog.iter().any(|m| {
        m.provider.as_str().eq_ignore_ascii_case(&provider)
            && (m.id.as_str().eq_ignore_ascii_case(&base)
                || m.id.as_str().to_ascii_lowercase().contains(&base_lc)
                || format!("{}/{}", m.provider.as_str(), m.id.as_str())
                    .eq_ignore_ascii_case(pattern))
    });
    if found {
        None
    } else {
        Some(format!(
            "Model \"{base}\" not found for provider \"{provider}\". Using custom model id."
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn all_available_models_span_the_full_registry() {
        // The full multi-provider registry (Pi `getAvailable`), not just one provider's catalog.
        let models = all_available_models(&ModelFile::default());
        assert!(!models.is_empty());
        let providers: std::collections::BTreeSet<&str> =
            models.iter().map(|m| m.provider.as_str()).collect();
        // Several distinct built-in providers are represented (anthropic/openai/together at minimum).
        assert!(
            providers.len() > 1,
            "expected multiple providers, got {providers:?}"
        );
        assert!(providers.contains("anthropic"));
        assert!(providers.contains("openai"));
        assert!(providers.contains("together"));
        // Neither the scripted double nor the unconfigured stand-in is a catalog entry.
        assert!(!providers.contains("faux"));
    }

    /// PROV-052. Replaces `defaults_and_faux_resolve_to_faux`, which was a **test-defect**: it
    /// pinned behaviour pi does not have. pi's scripted provider (`packages/ai/src/providers/faux.ts`)
    /// is exported only from the `pi-ai` package for tests — it is absent from
    /// `packages/ai/src/providers/all.ts`, it is not a member of `KnownProvider`, and
    /// `git grep faux v0.83.0 -- packages/coding-agent/src/` matches **zero** files. Neither a bare
    /// invocation nor any `--provider`/`--model` spelling can reach it in pi. This test was RED
    /// before the fix (`select_provider(None, .., None)` returned `FauxProvider`, id `"faux"`) and is
    /// GREEN after.
    #[test]
    fn no_flags_resolve_to_an_empty_catalog_never_to_a_test_double() {
        // The bare invocation: a zero-model provider, which `resolve_model` turns into
        // `model: None` + pi's `modelFallbackMessage` ⇒ the mode-gated stop in `main.rs` prints
        // `packages/coding-agent/src/main.ts:852-855`'s message and exits 1 in the non-interactive
        // modes, while interactive still opens a TUI to type `/login` into.
        let p = select_provider(None, None, None, &ModelFile::default(), None).unwrap();
        assert_eq!(p.id().as_str(), "unconfigured");
        assert!(
            p.models().is_empty(),
            "the no-credential fallback must expose no models — an available model here is what \
             silently launched the scripted double"
        );
        // A bare id with no `provider/` prefix is the same no-flag path.
        let p = select_provider(None, Some("faux-1"), None, &ModelFile::default(), None).unwrap();
        assert_eq!(p.id().as_str(), "unconfigured");
        assert!(p.models().is_empty());
        // An unrecognised prefix is the ordinary unknown-provider error, never a silent double.
        // (`Arc<dyn Provider>` is not `Debug`, so `expect_err` is unavailable — take the `Err` side.)
        let err = select_provider(
            None,
            Some("not-a-provider/x"),
            None,
            &ModelFile::default(),
            None,
        )
        .err()
        .expect("an unknown prefix is an error");
        assert!(err.to_string().contains("not a known provider"));
        // `faux` itself is selectable ONLY under this package's TEST-ONLY `faux` feature, which is
        // reached solely through the self-dev-dependency; the shipped binary has no such arm. That
        // half of the invariant is pinned by a Cargo-graph test that cannot be expressed here —
        // `crates/cyrup-provider/tests/faux_not_in_normal_build.rs`.
    }

    #[test]
    fn explicit_provider_override_wins_over_model_prefix() {
        // `--provider openai` with a bare model resolves to openai (Pi precedence).
        let p = select_provider(
            Some("openai"),
            Some("gpt-4o"),
            None,
            &ModelFile::default(),
            None,
        )
        .expect("openai built-in");
        assert_eq!(p.id().as_str(), "openai");
    }

    #[test]
    fn built_in_real_providers_resolve_from_the_registry() {
        let anthropic = select_provider(
            None,
            Some("anthropic/claude-opus"),
            None,
            &ModelFile::default(),
            None,
        )
        .expect("anthropic built-in");
        assert_eq!(anthropic.id().as_str(), "anthropic");
        let openai = select_provider(
            None,
            Some("openai/gpt-4o"),
            None,
            &ModelFile::default(),
            None,
        )
        .expect("openai built-in");
        assert_eq!(openai.id().as_str(), "openai");
    }

    /// SEAM-168 — the binary's resolver tells the session that what it resolves (and the launch
    /// provider) are the built-ins the session composes itself, so the session keeps them current
    /// with the pi.dev overlay. With `false` the installed provider stayed the overlay as it stood
    /// at selection (`cyrup-session-svc tests::live_registry`).
    #[test]
    fn the_builtin_resolver_resolves_the_sessions_builtins() {
        use cyrup_session_svc::ProviderResolver;
        let resolver = BuiltinProviderResolver::new(
            Arc::new(ModelFile::default()),
            Arc::new(InMemoryCredentialStore::new()),
        );
        assert!(resolver.resolves_builtins());
    }

    #[test]
    fn api_key_is_accepted_for_a_real_provider() {
        let p = select_provider(
            Some("openai"),
            Some("openai/gpt-4o"),
            Some("sk-runtime"),
            &ModelFile::default(),
            None,
        )
        .expect("openai built-in with runtime key");
        assert_eq!(p.id().as_str(), "openai");
    }

    #[test]
    fn together_kimi_resolves_to_together_provider() {
        let together = select_provider(
            None,
            Some("together/moonshotai/Kimi-K2.6"),
            None,
            &ModelFile::default(),
            None,
        )
        .expect("together is built-in");
        assert_eq!(together.id().as_str(), "together");
        assert!(
            together
                .models()
                .iter()
                .any(|m| m.id.as_str() == "moonshotai/Kimi-K2.6")
        );
    }

    #[test]
    fn unknown_model_within_known_provider_warns_but_resolvable_does_not() {
        let catalog = all_available_models(&ModelFile::default());
        // A real catalog model on a known provider → NO warning (the live path must not false-warn).
        assert_eq!(
            unknown_model_warning(None, Some("together/moonshotai/Kimi-K2.6"), &catalog),
            None
        );
        // Case-insensitive: the lowercased live-path spelling still resolves → no warning.
        assert_eq!(
            unknown_model_warning(None, Some("together/moonshotai/kimi-k2.6"), &catalog),
            None
        );
        // A bogus model id on a KNOWN provider → Pi's "Using custom model id." warning.
        let warn = unknown_model_warning(None, Some("openai/totally-made-up-9000"), &catalog)
            .expect("a warning for an unknown model on a known provider");
        assert!(warn.contains("totally-made-up-9000"));
        assert!(warn.contains("not found for provider \"openai\""));
        assert!(warn.contains("Using custom model id."));
        // Explicit `--provider` + a bogus id (no prefix) → same warning.
        let warn2 = unknown_model_warning(Some("openai"), Some("nope-model"), &catalog)
            .expect("explicit-provider warning");
        assert!(warn2.contains("not found for provider \"openai\""));
        // No `provider/` prefix and no `--provider` → unconfigured (no provider to diagnose) → NO warning.
        assert_eq!(unknown_model_warning(None, Some("gpt-4o"), &catalog), None);
        // No `--model` at all → nothing to diagnose.
        assert_eq!(unknown_model_warning(Some("openai"), None, &catalog), None);
    }

    #[test]
    fn no_model_with_configured_provider_launches_that_provider_default() {
        // Given a configured provider (Pi `hasConfiguredAuth` true — e.g. `TOGETHER_API_KEY` set) and
        // no `--model`/`--provider`, the launch model is that provider's curated default, NOT the
        // unconfigured stand-in
        // (Pi `findInitialModel` step 4, packages/coding-agent/src/core/model-resolver.ts:633-648).
        let together_configured = |m: &cyrup_provider::Model| m.provider.as_str() == "together";
        let (provider, pattern) =
            default_launch_model(None, None, &together_configured, &ModelFile::default())
                .expect("a configured provider yields a real launch model");
        assert_eq!(provider, "together");
        assert_ne!(provider, "unconfigured");
        // Pi `defaultModelPerProvider.together` — `together: "moonshotai/Kimi-K3"`,
        // packages/coding-agent/src/core/model-resolver.ts:47 @f1b2e77f5 (moved from Kimi-K2.6 at
        // v1.0.0; CFG-102).
        assert_eq!(pattern, "together/moonshotai/Kimi-K3");
    }

    #[test]
    fn no_model_with_codex_configured_launches_gpt_6_1_sol() {
        // CFG-102: the same launch path for a ChatGPT-OAuth-only user. Pi
        // `defaultModelPerProvider["openai-codex"]` is `"gpt-6.1-sol"`
        // (packages/coding-agent/src/core/model-resolver.ts:26 @f1b2e77f5, `12c416e1a`). This needs
        // BOTH the curated arm and the embedded catalog row: with the arm moved but the row absent,
        // `first_default_or_first` cannot find the default and falls back to another codex row.
        let codex_configured = |m: &cyrup_provider::Model| m.provider.as_str() == "openai-codex";
        let (provider, pattern) =
            default_launch_model(None, None, &codex_configured, &ModelFile::default())
                .expect("a configured provider yields a real launch model");
        assert_eq!(provider, "openai-codex");
        assert_eq!(pattern, "openai-codex/gpt-6.1-sol");
    }

    #[test]
    fn no_model_and_nothing_configured_yields_no_launch_model() {
        // Nothing configured ⇒ `None` ⇒ the caller keeps the zero-model `UnconfiguredProvider`, the
        // session builds modelless with pi's `modelFallbackMessage`, and the non-interactive modes
        // then stop (Pi `findInitialModel` step 5,
        // packages/coding-agent/src/core/model-resolver.ts:650-651 — `model: undefined` ⇒ the
        // mode-gated `packages/coding-agent/src/main.ts:852-855`).
        let nothing_configured = |_: &cyrup_provider::Model| false;
        assert_eq!(
            default_launch_model(None, None, &nothing_configured, &ModelFile::default()),
            None
        );
    }

    #[test]
    fn saved_settings_default_wins_over_curated_provider_default() {
        // A saved settings default `(provider, model)` that resolves in the registry wins over the
        // configured-provider curated default (Pi `findInitialModel` step 3,
        // packages/coding-agent/src/core/model-resolver.ts:621-631).
        let together_configured = |m: &cyrup_provider::Model| m.provider.as_str() == "together";
        // The saved default names together's curated model explicitly; still resolves to together.
        let (provider, pattern) = default_launch_model(
            Some("together"),
            Some("moonshotai/Kimi-K2.6"),
            &together_configured,
            &ModelFile::default(),
        )
        .expect("saved settings default resolves");
        assert_eq!(provider, "together");
        assert_eq!(pattern, "together/moonshotai/Kimi-K2.6");
    }

    #[test]
    fn truly_unknown_provider_errors_clearly() {
        let err = match select_provider(
            None,
            Some("definitely-not-a-provider/whatever"),
            None,
            &ModelFile::default(),
            None,
        ) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected an error for an unknown provider"),
        };
        assert!(err.contains("definitely-not-a-provider"));
        assert!(err.contains("not a known provider"));
        assert!(err.contains("together"));
        assert!(err.contains("anthropic"));
    }
}
