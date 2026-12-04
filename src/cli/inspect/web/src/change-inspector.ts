/**
 * Active Change-first composition root. It validates the reader profile before
 * semantic requests, stages one stamped generation, resolves the URL against
 * that generation, and then paints a DOM projection. Browser route/query state
 * never becomes Change semantic state; it only determines the bounded request.
 */

import {
  bootstrapCapability,
  installDefaultAuthCoordinator,
  requestReconnect,
  sessionCredentialVersion,
} from "./auth";
import {
  ChangeInspectorPageFailure,
  ChangeInspectorRecoveryFailure,
  ChangeInspectorRequestFailure,
  fetchChangeInspectorJSON,
  fetchChangeInspectorResponse,
} from "./change-inspector-http";
import {
  decodeInspectorIdentity,
  type InspectorIdentity,
} from "./change-inspector-identity";
import { installChangeInspectorInteraction } from "./change-inspector-interaction";
import {
  type ChangeInspectorReading,
  loadChangeInspectorReading,
} from "./change-inspector-reading";
import {
  prepareChangeInspectorShell,
  renderChangeInspector,
  renderChangeInspectorIdentity,
  renderChangeInspectorRefusal,
  renderChangeInspectorUnavailable,
} from "./change-inspector-render";
import {
  type ChangeInspectorRoute,
  firstPageQuery,
  formatChangeInspectorRoute,
  lensForRoute,
  parseChangeInspectorRoute,
  queryForLens,
} from "./change-inspector-router";
import {
  type ChangeInspectorSearchController,
  installChangeInspectorSearch,
} from "./change-inspector-search";
import {
  ChangeInspectorGenerationChanged,
  createChangeInspectorState,
  stageGeneration,
} from "./change-inspector-state";
import {
  revealChangeInspectorTimelineEvent,
  setChangeInspectorTimelineGroupExpanded,
} from "./change-inspector-timeline";
import {
  firstTimelineRoute,
  traverseTimelineTail,
} from "./change-inspector-timeline-boundary";
import { createTimelineMonitor } from "./change-inspector-timeline-monitor";
import {
  buildChangePageUrl,
  buildEventHistoryUrl,
  decodeChangePage,
  decodeEventHistory,
  decodeReaderProfile,
  type EventHistoryQuery,
  sameProfileGeneration,
} from "./change-protocol";
import {
  type ChangeInspectorAccess,
  type ChangeRecoveryStatus,
  decodeChangeRecoveryStatus,
} from "./change-recovery-protocol";
import { renderChangeRecovery } from "./change-recovery-render";
import {
  configureConnectionActions,
  getConnectionSnapshot,
  initConnectionControls,
  markRequestFailure,
  setRefreshState,
} from "./connection";
import { createDisclosure, type DisclosureController } from "./disclosure";

export interface ChangeInspectorOptions {
  poll?: boolean;
  reload?: () => void;
}

interface ProjectionRetryBudget {
  remaining: number;
}

type GenerationLoadOrigin = "route" | "poll" | "recovery";
type GenerationLoadOutcome = "published" | "quiet" | "failed" | "superseded";

type ChangeInspectorExactRoute = Exclude<
  ChangeInspectorRoute,
  { kind: "lens" | "timeline" | "event" | "invalid" }
>;

interface FocusedFilterDraft {
  input: HTMLInputElement;
  restoreFocus: boolean;
  value: string;
  selectionStart: number | null;
  selectionEnd: number | null;
  selectionDirection: "forward" | "backward" | "none" | null;
}

interface CredentialedInspectorIdentity {
  identity: InspectorIdentity;
  credentialVersion: number;
}

type ExactReadingPresentation =
  | { kind: "still_loading"; cancel(): void }
  | { kind: "retryable_failure"; message: string; retry(): void };

const EXACT_READING_SOFT_BUDGET_MS = 10_000;
const EXACT_READING_HARD_BUDGET_MS = 30_000;
const EXACT_POSTFLIGHT_TIMEOUT_MS = 3_000;
const IDENTITY_TIMEOUT_MS = 3_000;
const RECOVERY_STATUS_TIMEOUT_MS = 10_000;
const GENERATION_LOAD_TIMEOUT_MS = 30_000;
const POLL_HEALTHY_INTERVAL_MS = 3_000;
const POLL_BACKOFF_CAP_MS = 30_000;
const POLL_CYCLE_TIMEOUT_MS = 15_000;

class ChangeInspectorTimeout extends Error {}
class ChangeInspectorSessionChanged extends Error {}

type ReadingAbortReason =
  | "superseded"
  | "hard_budget"
  | "postflight_budget"
  | "refresh_expiry"
  | "cancelled"
  | "stopped";

const READING_ABORT_REASONS: readonly ReadingAbortReason[] = [
  "superseded",
  "hard_budget",
  "postflight_budget",
  "refresh_expiry",
  "cancelled",
  "stopped",
];

function readingAbortReason(value: unknown): ReadingAbortReason | null {
  return typeof value === "string" &&
    READING_ABORT_REASONS.includes(value as ReadingAbortReason)
    ? (value as ReadingAbortReason)
    : null;
}

class ReadingAttempt {
  private readonly controller = new AbortController();
  private readonly timers = new Set<ReturnType<typeof setTimeout>>();
  private readonly parentSignal: AbortSignal | null;
  private readonly onParentAbort: (() => void) | null;
  reason: ReadingAbortReason | null = null;

  constructor(parentSignal?: AbortSignal) {
    this.parentSignal = parentSignal ?? null;
    this.onParentAbort =
      parentSignal === undefined
        ? null
        : () => {
            this.abort(readingAbortReason(parentSignal.reason) ?? "superseded");
          };
    if (parentSignal?.aborted) this.onParentAbort?.();
    else
      parentSignal?.addEventListener(
        "abort",
        this.onParentAbort as () => void,
        {
          once: true,
        },
      );
  }

  get signal(): AbortSignal {
    return this.controller.signal;
  }

  schedule(
    callback: () => void,
    delayMs: number,
  ): ReturnType<typeof setTimeout> {
    const timer = setTimeout(() => {
      this.timers.delete(timer);
      callback();
    }, delayMs);
    this.timers.add(timer);
    return timer;
  }

  clearTimer(timer: ReturnType<typeof setTimeout>): void {
    clearTimeout(timer);
    this.timers.delete(timer);
  }

  run<T>(operation: () => Promise<T>): Promise<T> {
    if (this.signal.aborted) {
      return Promise.reject(new ChangeInspectorRequestFailure("aborted"));
    }
    return new Promise<T>((resolve, reject) => {
      let settled = false;
      const finish = (callback: () => void) => {
        if (settled) return;
        settled = true;
        this.signal.removeEventListener("abort", onAbort);
        callback();
      };
      const onAbort = () =>
        finish(() => reject(new ChangeInspectorRequestFailure("aborted")));
      this.signal.addEventListener("abort", onAbort, { once: true });
      if (this.signal.aborted) {
        onAbort();
        return;
      }
      operation().then(
        (value) => finish(() => resolve(value)),
        (error: unknown) => finish(() => reject(error)),
      );
    });
  }

  abort(reason: ReadingAbortReason): void {
    if (this.reason !== null) return;
    this.reason = reason;
    for (const timer of this.timers) clearTimeout(timer);
    this.timers.clear();
    this.controller.abort(reason);
  }

  dispose(): void {
    for (const timer of this.timers) clearTimeout(timer);
    this.timers.clear();
    if (this.parentSignal !== null && this.onParentAbort !== null) {
      this.parentSignal.removeEventListener("abort", this.onParentAbort);
    }
    if (activeReadingAttempt === this) activeReadingAttempt = null;
  }
}

type GenerationAbortReason = "superseded" | "stopped" | "generation_budget";

/** Cancellation and settlement for one generation phase, subordinate to requestEpoch. */
class GenerationAttempt {
  private readonly controller = new AbortController();
  private readonly timer = setTimeout(
    () => this.abort("generation_budget"),
    GENERATION_LOAD_TIMEOUT_MS,
  );

  get signal(): AbortSignal {
    return this.controller.signal;
  }

  run<T>(operation: () => Promise<T>): Promise<T> {
    if (this.signal.aborted) {
      return Promise.reject(new ChangeInspectorRequestFailure("aborted"));
    }
    return new Promise<T>((resolve, reject) => {
      let settled = false;
      const finish = (callback: () => void) => {
        if (settled) return;
        settled = true;
        this.signal.removeEventListener("abort", onAbort);
        callback();
      };
      const onAbort = () =>
        finish(() => reject(new ChangeInspectorRequestFailure("aborted")));
      this.signal.addEventListener("abort", onAbort, { once: true });
      try {
        operation().then(
          (value) => finish(() => resolve(value)),
          (error: unknown) => finish(() => reject(error)),
        );
      } catch (error) {
        finish(() => reject(error));
      }
    });
  }

  abort(reason: GenerationAbortReason): void {
    clearTimeout(this.timer);
    if (!this.signal.aborted) this.controller.abort(reason);
  }

  finishStaging(): void {
    clearTimeout(this.timer);
  }

  dispose(): void {
    this.finishStaging();
    if (activeGenerationAttempt === this) activeGenerationAttempt = null;
  }
}

let pollTimer: ReturnType<typeof setTimeout> | null = null;
let routeListener: (() => void) | null = null;
let filterInput: HTMLInputElement | null = null;
let searchController: ChangeInspectorSearchController | null = null;
let connectionControlsInitialized = false;
let filterDisclosure: DisclosureController | null = null;
let viewDisclosure: DisclosureController | null = null;
let interactionStop: (() => void) | null = null;
let timelineSearchFocusIntentStop: (() => void) | null = null;
let pollCoordinatorStop: (() => void) | null = null;
let recoveryStop: (() => void) | null = null;
let refreshSettleTimer: ReturnType<typeof setTimeout> | null = null;
let requestEpoch = 0;
let compositionEpoch = 0;
let activeReadingAttempt: ReadingAttempt | null = null;
let activeGenerationAttempt: GenerationAttempt | null = null;
let activePollCycleController: AbortController | null = null;

function advanceRequestEpoch(
  reason: "superseded" | "stopped" = "superseded",
  abortPollCycle = true,
): number {
  requestEpoch += 1;
  if (abortPollCycle) activePollCycleController?.abort(reason);
  activeReadingAttempt?.abort(reason);
  activeGenerationAttempt?.abort(reason);
  return requestEpoch;
}

function activateReadingAttempt(parentSignal?: AbortSignal): ReadingAttempt {
  activeReadingAttempt?.abort("superseded");
  const attempt = new ReadingAttempt(parentSignal);
  activeReadingAttempt = attempt;
  return attempt;
}

function clearRefreshSettleTimer(): void {
  if (refreshSettleTimer !== null) clearTimeout(refreshSettleTimer);
  refreshSettleTimer = null;
}

function currentRoute(): ChangeInspectorRoute {
  return parseChangeInspectorRoute(location.hash || "#/timeline");
}

function newProjectionRetryBudget(): ProjectionRetryBudget {
  return { remaining: 1 };
}

function consumeProjectionRetry(budget: ProjectionRetryBudget): boolean {
  if (budget.remaining === 0) return false;
  budget.remaining -= 1;
  return true;
}

function snapshotFilterDraft(
  input: HTMLInputElement,
  restoreFocus: boolean,
): FocusedFilterDraft {
  return {
    input,
    restoreFocus,
    value: input.value,
    selectionStart: input.selectionStart,
    selectionEnd: input.selectionEnd,
    selectionDirection: input.selectionDirection,
  };
}

function capturePollFilterDraft(): FocusedFilterDraft | null {
  if (filterInput === null) return null;
  const focused = document.activeElement === filterInput;
  // Always retain the input identity for a poll, even when it is clean and
  // unfocused at request start. The reader may focus and edit it while that
  // asynchronous generation read is in flight; paint snapshots the live value
  // immediately before render so the late response cannot erase that draft.
  return snapshotFilterDraft(filterInput, focused);
}

async function withinTimeout<T>(
  operation: Promise<T>,
  timeoutMs: number,
  message: string,
): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | null = null;
  try {
    return await Promise.race([
      operation,
      new Promise<never>((_resolve, reject) => {
        timer = setTimeout(
          () => reject(new ChangeInspectorTimeout(message)),
          timeoutMs,
        );
      }),
    ]);
  } finally {
    if (timer !== null) clearTimeout(timer);
  }
}

/** Stop the active composition without touching the quarantined legacy reader. */
export function stopChangeInspector(): void {
  compositionEpoch += 1;
  advanceRequestEpoch("stopped");
  if (pollTimer !== null) clearTimeout(pollTimer);
  pollTimer = null;
  pollCoordinatorStop?.();
  pollCoordinatorStop = null;
  recoveryStop?.();
  recoveryStop = null;
  clearRefreshSettleTimer();
  if (routeListener !== null)
    window.removeEventListener("hashchange", routeListener);
  routeListener = null;
  searchController?.stop();
  searchController = null;
  filterInput = null;
  filterDisclosure?.dispose();
  filterDisclosure = null;
  viewDisclosure?.dispose();
  viewDisclosure = null;
  interactionStop?.();
  interactionStop = null;
  timelineSearchFocusIntentStop?.();
  timelineSearchFocusIntentStop = null;
}

/** Start the only active Inspector reader composition. */
export async function bootstrapChangeInspector(
  options: ChangeInspectorOptions = {},
): Promise<void> {
  stopChangeInspector();
  const composition = compositionEpoch;
  const isCurrentComposition = (): boolean => composition === compositionEpoch;
  const capability = bootstrapCapability();
  if (capability.token !== null) {
    (options.reload ?? (() => location.reload()))();
    return;
  }
  installDefaultAuthCoordinator();
  const refreshEnabled = options.poll !== false;
  const state = createChangeInspectorState(currentRoute());
  let access: ChangeInspectorAccess = "derived";
  let fallbackValidated = false;
  let recoveryStatus: ChangeRecoveryStatus | null = null;
  let lastRefreshedRebuild: string | null = null;
  let recoveryError: string | null = null;
  let recoveryPending: "fallback" | "derived" | "retry" | "cancel" | null =
    null;
  let recoveryObservationEpoch = 0;
  let recoveryController: AbortController | null = null;
  let recoveryTimer: ReturnType<typeof setTimeout> | null = null;
  let reloadSelectedAccess: () => void = () => {};
  let selectRecoveryAccess: (next: ChangeInspectorAccess) => void = () => {};
  const fetchEntryJSON = async (
    path: string,
    signal?: AbortSignal,
  ): Promise<unknown> => {
    const response = await fetchChangeInspectorResponse(path, {
      access,
      signal,
    });
    if (
      access === "authoritative" &&
      response.accessSource !== "authoritative-fallback"
    )
      throw new ChangeInspectorRequestFailure("protocol");
    return response.value;
  };
  const renderRecovery = () =>
    renderChangeRecovery(
      {
        status: recoveryStatus,
        error: recoveryError,
        access,
        fallbackValidated,
        pending: recoveryPending,
        statusPending:
          recoveryController !== null && !recoveryController.signal.aborted,
      },
      {
        wait: () => {
          if (recoveryController === null || recoveryController.signal.aborted)
            void refreshRecoveryStatus();
        },
        fallback: () => selectRecoveryAccess("authoritative"),
        derived: () => selectRecoveryAccess("derived"),
        retry: () => void controlRecovery("retry"),
        cancel: () => void controlRecovery("cancel"),
      },
    );
  const acceptRecoveryStatus = (decoded: ChangeRecoveryStatus): void => {
    // A fast rebuild can finish between observations, including in the retry
    // response itself. Re-read through the normal currentness checks once;
    // recovery status alone never authorizes publishing a reading.
    const becameCurrent =
      decoded.servingCurrent &&
      (recoveryStatus?.servingCurrent !== true ||
        recoveryStatus.rebuildInFlight);
    // The last completed job and the job currently running have separate
    // identities. A subsequent read can already own this child.
    const child = decoded.child;
    const completedRebuild =
      child?.lastCompletedKind === "rebuild" &&
      child.lastCompletedOutcome === "succeeded" &&
      child.lastCompletedRequestId !== null &&
      !decoded.rebuildInFlight &&
      (child.state === "completed" ||
        (child.state === "running" &&
          child.operation !== null &&
          child.lastCompletedOperation !== null &&
          child.operation > child.lastCompletedOperation)) &&
      child.lastCompletedRequestId !== lastRefreshedRebuild;
    if (completedRebuild) lastRefreshedRebuild = child.lastCompletedRequestId;
    recoveryStatus = decoded;
    recoveryError = null;
    renderRecovery();
    if (becameCurrent || completedRebuild) reloadSelectedAccess();
  };
  const refreshRecoveryStatus = async (): Promise<void> => {
    // This observation replaces any queued rebuild poll, including when the
    // reader explicitly checks status before that poll's deadline.
    if (recoveryTimer !== null) clearTimeout(recoveryTimer);
    recoveryTimer = null;
    const observation = ++recoveryObservationEpoch;
    const credentialVersion = sessionCredentialVersion();
    recoveryController?.abort("superseded");
    const controller = new AbortController();
    recoveryController = controller;
    renderRecovery();
    let onAbort!: () => void;
    const aborted = new Promise<never>((_resolve, reject) => {
      onAbort = () => reject(new ChangeInspectorRequestFailure("aborted"));
      controller.signal.addEventListener("abort", onAbort, { once: true });
    });
    const deadline = setTimeout(
      () => controller.abort("timeout"),
      RECOVERY_STATUS_TIMEOUT_MS,
    );
    try {
      const decoded = decodeChangeRecoveryStatus(
        await Promise.race([
          fetchChangeInspectorJSON("/api/derived-access/status", {
            reportConnection: false,
            signal: controller.signal,
          }),
          aborted,
        ]),
      );
      if (decoded === null) throw new Error("unsupported recovery status");
      if (
        observation !== recoveryObservationEpoch ||
        credentialSessionChanged(credentialVersion) ||
        !isCurrentComposition()
      )
        return;
      acceptRecoveryStatus(decoded);
    } catch (error) {
      if (
        observation !== recoveryObservationEpoch ||
        credentialSessionChanged(credentialVersion) ||
        !isCurrentComposition() ||
        (controller.signal.aborted && controller.signal.reason !== "timeout")
      )
        return;
      recoveryStatus = null;
      recoveryError =
        controller.signal.reason === "timeout"
          ? "Status check timed out"
          : error instanceof Error
            ? error.message
            : String(error);
      renderRecovery();
    } finally {
      clearTimeout(deadline);
      controller.signal.removeEventListener("abort", onAbort);
      // Only the owning observation may clear the pending UI or reschedule.
      // A superseded request can finish after its replacement has started.
      if (recoveryController === controller) {
        recoveryController = null;
        if (isCurrentComposition()) {
          renderRecovery();
          if (recoveryTimer !== null) clearTimeout(recoveryTimer);
          recoveryTimer =
            recoveryPending === null &&
            (recoveryStatus?.rebuildInFlight ||
              recoveryStatus?.child?.observationPending ||
              ["starting", "initializing", "running"].includes(
                recoveryStatus?.child?.state ?? "",
              ))
              ? setTimeout(() => void refreshRecoveryStatus(), 750)
              : null;
        }
      }
    }
  };
  const controlRecovery = async (action: "retry" | "cancel"): Promise<void> => {
    if (recoveryPending !== null) return;
    recoveryPending = action;
    recoveryController?.abort("control");
    if (recoveryTimer !== null) clearTimeout(recoveryTimer);
    recoveryTimer = null;
    recoveryObservationEpoch += 1;
    const credentialVersion = sessionCredentialVersion();
    renderRecovery();
    try {
      const path =
        action === "retry"
          ? "/api/derived-access/retry"
          : "/api/derived-access/cancel";
      const decoded = decodeChangeRecoveryStatus(
        await fetchChangeInspectorJSON(path, {
          method: "POST",
          reportConnection: false,
        }),
      );
      if (decoded === null) throw new Error("unsupported recovery status");
      if (
        !isCurrentComposition() ||
        credentialSessionChanged(credentialVersion)
      )
        return;
      acceptRecoveryStatus(decoded);
    } catch (error) {
      if (
        !isCurrentComposition() ||
        credentialSessionChanged(credentialVersion)
      )
        return;
      recoveryStatus = null;
      recoveryError = error instanceof Error ? error.message : String(error);
    } finally {
      if (isCurrentComposition()) {
        recoveryPending = null;
        recoveryObservationEpoch += 1;
        renderRecovery();
        if (!credentialSessionChanged(credentialVersion))
          void refreshRecoveryStatus();
      }
    }
  };
  recoveryStop = () => {
    recoveryObservationEpoch += 1;
    recoveryController?.abort("stopped");
    recoveryController = null;
    if (recoveryTimer !== null) clearTimeout(recoveryTimer);
    recoveryTimer = null;
  };
  const credentialSessionChanged = (startedAt: number): boolean =>
    sessionCredentialVersion() !== startedAt;
  const showAcceptedPublication = (
    transition: "initial" | "unchanged" | "changed",
    origin: GenerationLoadOrigin,
  ): void => {
    if (!refreshEnabled) return;
    clearRefreshSettleTimer();
    if (transition === "changed" && origin !== "route") {
      setRefreshState("updated");
      refreshSettleTimer = setTimeout(() => {
        refreshSettleTimer = null;
        setRefreshState("watching");
      }, 1200);
      return;
    }
    setRefreshState("watching");
  };
  const showPollFailure = (): void => {
    if (!refreshEnabled) return;
    clearRefreshSettleTimer();
    setRefreshState("degraded");
  };
  const navigate = (
    route: Exclude<ChangeInspectorRoute, { kind: "invalid" }>,
  ) => {
    const hash = formatChangeInspectorRoute(route);
    if (location.hash !== hash) location.hash = hash;
    else void onRoute();
  };
  // File navigation search is route state so reload/copy/Back remain honest,
  // but typing it must not create a history entry per character. It refines
  // the same exact document and still goes through the normal route epoch.
  const replace = (
    route: Exclude<ChangeInspectorRoute, { kind: "invalid" }>,
  ) => {
    const hash = formatChangeInspectorRoute(route);
    if (location.hash === hash) return;
    history.replaceState(history.state, "", hash);
    void onRoute();
  };
  let reading: ChangeInspectorReading | null = null;
  let readingRefusal: string | null = null;
  let exactReadingPresentation: ExactReadingPresentation | null = null;
  let visibleReading = "";
  const timelineMonitor = createTimelineMonitor();
  let pendingTimelineSearchFocus = false;
  const cancelPendingTimelineSearchFocus = () => {
    pendingTimelineSearchFocus = false;
  };
  document.addEventListener("focusin", cancelPendingTimelineSearchFocus, true);
  document.addEventListener(
    "pointerdown",
    cancelPendingTimelineSearchFocus,
    true,
  );
  timelineSearchFocusIntentStop = () => {
    document.removeEventListener(
      "focusin",
      cancelPendingTimelineSearchFocus,
      true,
    );
    document.removeEventListener(
      "pointerdown",
      cancelPendingTimelineSearchFocus,
      true,
    );
  };
  // Reader activity is a presentation-only reason to hold a live head page.
  // The monitor's `park` operation is idempotent and never changes the route
  // or server authority. Only the follow-to-park transition needs a repaint;
  // selection and reveal already update their own Timeline presentation.
  const parkTimelineMonitoring = () => {
    if (timelineMonitor.snapshot()?.mode === "following") {
      timelineMonitor.park();
      paint();
    }
  };
  const paint = (pollDraft: FocusedFilterDraft | null = null) => {
    // A poll snapshots an uncommitted search before its asynchronous read
    // begins. Prefer the live draft if the user kept typing. Value preservation
    // does not steal focus from another control; focus is restored only when
    // the input still owns it or refresh transiently left focus on body.
    const draft =
      pollDraft !== null && filterInput === pollDraft.input
        ? snapshotFilterDraft(
            filterInput,
            document.activeElement === filterInput ||
              (document.activeElement === document.body &&
                pollDraft.restoreFocus),
          )
        : null;
    const snapshot = state.snapshot();
    const monitor = timelineMonitor.snapshot();
    renderChangeInspector(
      snapshot,
      { navigate, replace, parkTimelineMonitoring },
      {
        reading,
        refusal: readingRefusal,
        exactReading: exactReadingPresentation,
        timeline: monitor,
      },
    );
    renderRecovery();
    if (draft !== null && filterInput !== null) {
      filterInput.value = draft.value;
      if (draft.restoreFocus) filterInput.focus({ preventScroll: true });
      if (draft.selectionStart !== null && draft.selectionEnd !== null) {
        filterInput.setSelectionRange(
          draft.selectionStart,
          draft.selectionEnd,
          draft.selectionDirection ?? undefined,
        );
      }
    }
    // The parked monitor can still retain the prior head while a routed page
    // is loading. Do not publish those stale logical rows to the interaction
    // owner when no Timeline generation is actually mounted; pending page and
    // global-boundary selections must land against the destination page.
    const interactiveTimeline =
      (snapshot.route.kind === "timeline" || snapshot.route.kind === "event") &&
      snapshot.generation !== null
        ? snapshot.route.kind === "timeline"
          ? (monitor?.display ?? snapshot.generation.history)
          : snapshot.generation.history
        : null;
    interaction?.sync(snapshot, interactiveTimeline);
    searchController?.sync();
    if (pendingTimelineSearchFocus) {
      if (
        snapshot.route.kind !== "timeline" &&
        snapshot.route.kind !== "event"
      ) {
        pendingTimelineSearchFocus = false;
      } else {
        const timeline = document.querySelector<HTMLElement>("#timeline");
        if (timeline !== null) {
          pendingTimelineSearchFocus = false;
          timeline.focus({ preventScroll: true });
        }
      }
    }
  };
  let interaction: ReturnType<typeof installChangeInspectorInteraction> | null =
    null;
  // The filter identity of a history request: its query without either
  // positional anchor, so two pages of the same filtered stream compare equal
  // no matter where each one starts.
  const eventHistoryFilters = (query: EventHistoryQuery): string =>
    buildEventHistoryUrl({ ...query, after: undefined, at: undefined });
  // One function owns the history-page URL for every timeline and event route.
  // An exact event the loaded page already carries under the same filters
  // reads from that page; a deep link, an off-page event, or a filter change
  // re-centers honestly on the requested event.
  const historyPageUrl = (
    route: Extract<
      ChangeInspectorRoute,
      { kind: "timeline" } | { kind: "event" }
    >,
  ): string => {
    if (route.kind === "timeline") {
      return buildEventHistoryUrl(route.historyQuery);
    }
    const staged = state.snapshot().generation?.history ?? null;
    if (
      visibleRequest !== "" &&
      staged !== null &&
      visibleHistoryFilters === eventHistoryFilters(route.historyQuery) &&
      staged.entries.some((entry) => entry.eventId === route.eventId)
    ) {
      return visibleRequest;
    }
    return buildEventHistoryUrl({
      ...route.historyQuery,
      after: undefined,
      at: route.eventId,
    });
  };
  const requestKey = (
    route: Exclude<ChangeInspectorRoute, { kind: "invalid" }>,
  ): string =>
    route.kind === "timeline" || route.kind === "event"
      ? historyPageUrl(route)
      : buildChangePageUrl("changes", queryForLens("changes", route.query));
  const generationPageRequests = (
    route: Exclude<ChangeInspectorRoute, { kind: "invalid" }>,
  ): { changes: string; attention: string } => {
    const query =
      route.kind === "timeline" || route.kind === "event" ? {} : route.query;
    const activeLens = lensForRoute(route);
    // A continuation belongs only to its own lens, and so does an explicit
    // order: the companion is page one in its own lens default. Each lens
    // defaults differently, so carrying the active lens's order across would
    // make an explicit default reload the generation for no visible change.
    const { order: _order, ...companion } = firstPageQuery(query);
    return {
      changes: buildChangePageUrl(
        "changes",
        activeLens === "changes" ? query : companion,
      ),
      attention: buildChangePageUrl(
        "attention",
        activeLens === "attention" ? query : companion,
      ),
    };
  };
  let visibleRequest = "";
  let visibleAccess: ChangeInspectorAccess | null = null;
  // Request identities belong to the one published generation, not a cache.
  let visiblePageRequests: ReturnType<typeof generationPageRequests> | null =
    null;
  /** The filter identity of the history page `visibleRequest` loaded. */
  let visibleHistoryFilters = "";
  const clearVisibleRequest = (): void => {
    visibleRequest = "";
    visibleAccess = null;
    visiblePageRequests = null;
    visibleHistoryFilters = "";
  };
  let pendingReading: { key: string; token: symbol } | null = null;
  let pendingAuthorityTraversal: { token: symbol; epoch: number } | null = null;
  let releaseQueuedPoll: () => void = () => {};
  let revalidateIdentityForCurrentSession: () => void = () => {};
  let pollRequiresFullValidation = false;
  let generationNeedsRetry = false;

  const readingKey = (
    route: ChangeInspectorExactRoute,
    projectionStamp: string,
    credentialVersion: number,
  ): string => {
    // File/fact/search focus refines presentation of an accepted document.
    // Keep the full route separately for ownership of every in-flight read.
    const documentRoute =
      "focus" in route ? { ...route, focus: undefined } : route;
    return `${formatChangeInspectorRoute(documentRoute)}\u0000${projectionStamp}\u0000${credentialVersion}`;
  };

  const clearReading = (): void => {
    reading = null;
    readingRefusal = null;
    exactReadingPresentation = null;
    visibleReading = "";
  };
  const retireSemanticState = (): void => {
    clearVisibleRequest();
    pendingTimelineSearchFocus = false;
    clearReading();
    timelineMonitor.reset();
    state.clearGeneration();
  };
  const observeRecoveryFailure = (error: unknown): void => {
    fallbackValidated = false;
    recoveryError = error instanceof Error ? error.message : String(error);
    renderRecovery();
    void refreshRecoveryStatus();
  };

  const showRetryableReadingFailure = (
    message: string,
    pollDraft: FocusedFilterDraft | null,
  ): void => {
    reading = null;
    readingRefusal = null;
    exactReadingPresentation = {
      kind: "retryable_failure",
      message,
      retry: () => {
        void onRoute();
      },
    };
    paint(pollDraft);
  };

  const loadReading = async (
    route: Exclude<ChangeInspectorRoute, { kind: "invalid" }>,
    expectedProjectionStamp: string,
    epoch: number,
    retryBudget: ProjectionRetryBudget,
    pollDraft: FocusedFilterDraft | null = null,
    origin: GenerationLoadOrigin = "route",
    credentialVersion = sessionCredentialVersion(),
  ): Promise<void> => {
    if (
      route.kind === "lens" ||
      route.kind === "timeline" ||
      route.kind === "event"
    ) {
      clearReading();
      return;
    }
    const requested = formatChangeInspectorRoute(route);
    // Exact contextual documents are projections, not route-owned cache
    // entries. The same deep link must be hydrated again when a poll stages a
    // newer projection generation or it can retain stale facts indefinitely.
    const requestedReading = readingKey(
      route,
      expectedProjectionStamp,
      credentialVersion,
    );
    if (visibleReading === requestedReading && reading !== null) return;
    reading = null;
    readingRefusal = null;
    exactReadingPresentation = null;
    visibleReading = requestedReading;
    paint(pollDraft);
    const pendingToken = Symbol("exact-reading");
    pendingReading = { key: requestedReading, token: pendingToken };
    const attempt = activateReadingAttempt();
    try {
      const softBudget = attempt.schedule(() => {
        if (epoch !== requestEpoch || attempt.signal.aborted) return;
        exactReadingPresentation = {
          kind: "still_loading",
          cancel: () => attempt.abort("cancelled"),
        };
        paint(pollDraft);
      }, EXACT_READING_SOFT_BUDGET_MS);
      const hardBudget = attempt.schedule(
        () => attempt.abort("hard_budget"),
        EXACT_READING_HARD_BUDGET_MS,
      );
      const loaded = await attempt.run(() =>
        loadChangeInspectorReading(
          route,
          expectedProjectionStamp,
          attempt.signal,
        ),
      );
      attempt.clearTimer(softBudget);
      attempt.clearTimer(hardBudget);
      const postflightBudget = attempt.schedule(
        () => attempt.abort("postflight_budget"),
        EXACT_POSTFLIGHT_TIMEOUT_MS,
      );
      const postflight = decodeReaderProfile(
        await attempt.run(() =>
          fetchEntryJSON("/api/v2/profile", attempt.signal),
        ),
      );
      attempt.clearTimer(postflightBudget);
      if (epoch !== requestEpoch || currentRoute().kind === "invalid") return;
      if (credentialSessionChanged(credentialVersion)) {
        throw new ChangeInspectorSessionChanged();
      }
      const staged = state.snapshot().generation;
      if (
        staged === null ||
        formatChangeInspectorRoute(
          currentRoute() as Exclude<ChangeInspectorRoute, { kind: "invalid" }>,
        ) !== requested ||
        !sameProfileGeneration(staged.profile, postflight)
      ) {
        throw new ChangeInspectorGenerationChanged();
      }
      reading = loaded;
      readingRefusal = null;
      exactReadingPresentation = null;
      paint(pollDraft);
    } catch (error) {
      if (epoch !== requestEpoch) return;
      if (attempt.reason === "superseded" || attempt.reason === "stopped") {
        return;
      }
      const retryableMessage =
        attempt.reason === "hard_budget"
          ? "exact reading timed out"
          : attempt.reason === "postflight_budget"
            ? "exact reading postflight timed out"
            : attempt.reason === "cancelled"
              ? "exact reading cancelled"
              : null;
      if (retryableMessage !== null) {
        showRetryableReadingFailure(retryableMessage, pollDraft);
        return;
      }
      if (
        error instanceof ChangeInspectorRequestFailure &&
        error.kind === "aborted"
      ) {
        return;
      }
      const sessionChanged =
        error instanceof ChangeInspectorSessionChanged && origin === "route";
      if (
        (error instanceof ChangeInspectorGenerationChanged ||
          sessionChanged ||
          (error instanceof ChangeInspectorPageFailure &&
            (error.code === "stale_projection" ||
              error.code === "moving_journal"))) &&
        consumeProjectionRetry(retryBudget)
      ) {
        if (sessionChanged) revalidateIdentityForCurrentSession();
        await loadGeneration(route, retryBudget, pollDraft, origin);
        return;
      }
      if (
        error instanceof ChangeInspectorRequestFailure &&
        !(error instanceof ChangeInspectorPageFailure)
      ) {
        if (
          error instanceof ChangeInspectorRecoveryFailure &&
          error.document.kind === "projection" &&
          access === "authoritative"
        ) {
          const accepted = state.snapshot().generation;
          try {
            const postflight = decodeReaderProfile(
              await fetchEntryJSON("/api/v2/profile", attempt.signal),
            );
            if (
              accepted !== null &&
              sameProfileGeneration(accepted.profile, postflight)
            ) {
              reading = null;
              exactReadingPresentation = null;
              readingRefusal = `Exact surface unavailable: ${error.message}`;
              observeRecoveryFailure(error);
              paint(pollDraft);
              return;
            }
          } catch {
            // A failed postflight cannot preserve the surrounding generation.
          }
          retireSemanticState();
          showPollFailure();
          renderChangeInspectorRefusal(error);
          observeRecoveryFailure(error);
          return;
        }
        showRetryableReadingFailure(
          `Reader refused this exact surface: ${error.message}`,
          pollDraft,
        );
        return;
      }
      reading = null;
      exactReadingPresentation = null;
      readingRefusal = error instanceof Error ? error.message : String(error);
      paint(pollDraft);
    } finally {
      attempt.dispose();
      if (pendingReading?.token === pendingToken) pendingReading = null;
      releaseQueuedPoll();
    }
  };

  const loadGeneration = async (
    route: Exclude<ChangeInspectorRoute, { kind: "invalid" }>,
    retryBudget: ProjectionRetryBudget,
    pollDraft: FocusedFilterDraft | null = null,
    origin: GenerationLoadOrigin = "route",
    parentSignal?: AbortSignal,
    allowUnchangedPoll = false,
  ): Promise<GenerationLoadOutcome> => {
    const credentialVersion = sessionCredentialVersion();
    const epoch = advanceRequestEpoch("superseded", origin !== "poll");
    const generationAttempt =
      origin === "poll" ? null : new GenerationAttempt();
    if (generationAttempt !== null) activeGenerationAttempt = generationAttempt;
    const signal = generationAttempt?.signal ?? parentSignal;
    const generationJSON = (request: string): Promise<unknown> => {
      if (epoch !== requestEpoch || signal?.aborted) {
        return Promise.reject(new ChangeInspectorRequestFailure("aborted"));
      }
      const fetchDocument = () => fetchEntryJSON(request, signal);
      return generationAttempt === null
        ? fetchDocument()
        : generationAttempt.run(fetchDocument);
    };
    let refreshAttempt: ReadingAttempt | null = null;
    let refreshPendingToken: symbol | null = null;
    try {
      // The page this load will publish is decided once, before any staged
      // state can shift beneath it: the same URL is fetched and then recorded
      // as the visible request.
      const request = requestKey(route);
      const profile = decodeReaderProfile(
        await generationJSON("/api/v2/profile"),
      );
      if (epoch !== requestEpoch || signal?.aborted) return "superseded";
      if (profile.availability !== "ready") {
        retireSemanticState();
        renderChangeInspectorUnavailable(profile.availability);
        void refreshRecoveryStatus();
        return "failed";
      }
      const browserRoute = currentRoute();
      if (
        origin === "poll" &&
        allowUnchangedPoll &&
        !pollRequiresFullValidation &&
        browserRoute.kind !== "invalid" &&
        formatChangeInspectorRoute(browserRoute) ===
          formatChangeInspectorRoute(route) &&
        !credentialSessionChanged(credentialVersion) &&
        visibleAccess === access &&
        state.matchesPublishedProfile(profile, credentialVersion)
      ) {
        return "quiet";
      }
      const pageRequests = generationPageRequests(route);
      const historyRequest =
        route.kind === "timeline" || route.kind === "event"
          ? generationJSON(request).then(decodeEventHistory)
          : Promise.resolve(null);
      const [changes, attention, history] = await Promise.all([
        generationJSON(pageRequests.changes).then((value) =>
          decodeChangePage(value, { lens: "changes", bounded: true }),
        ),
        generationJSON(pageRequests.attention).then((value) =>
          decodeChangePage(value, { lens: "attention", bounded: true }),
        ),
        historyRequest,
      ]);
      const postflight = decodeReaderProfile(
        await generationJSON("/api/v2/profile"),
      );
      if (epoch !== requestEpoch || signal?.aborted) return "superseded";
      const staged = stageGeneration(
        profile,
        changes,
        attention,
        postflight,
        history,
      );
      // The exact reading has its own deadline. Keep ownership through its
      // postflight, including recovery before the first published generation.
      generationAttempt?.finishStaging();
      const hasExactReading =
        route.kind !== "lens" &&
        route.kind !== "timeline" &&
        route.kind !== "event";
      const holdsManualReadingRetry =
        origin !== "route" &&
        hasExactReading &&
        exactReadingPresentation?.kind === "retryable_failure";
      const refreshesExactReading =
        origin !== "route" && hasExactReading && !holdsManualReadingRetry;
      let acceptedReading: ChangeInspectorReading | null = null;
      let acceptedReadingKey = "";
      if (refreshesExactReading) {
        acceptedReadingKey = readingKey(
          route,
          changes.projectionStamp,
          credentialVersion,
        );
        if (visibleReading === acceptedReadingKey && reading !== null) {
          acceptedReading = reading;
        } else {
          const displayedGeneration = state.snapshot().generation;
          refreshPendingToken = Symbol("exact-reading-refresh");
          pendingReading = {
            key:
              displayedGeneration === null
                ? visibleReading
                : readingKey(
                    route,
                    displayedGeneration.changes.projectionStamp,
                    credentialVersion,
                  ),
            token: refreshPendingToken,
          };
          const attempt = activateReadingAttempt(parentSignal);
          refreshAttempt = attempt;
          const refreshBudget = attempt.schedule(
            () => attempt.abort("refresh_expiry"),
            EXACT_READING_SOFT_BUDGET_MS,
          );
          const loaded = await attempt.run(() =>
            loadChangeInspectorReading(
              route,
              changes.projectionStamp,
              attempt.signal,
            ),
          );
          const readingPostflight = decodeReaderProfile(
            await attempt.run(() =>
              fetchEntryJSON("/api/v2/profile", attempt.signal),
            ),
          );
          attempt.clearTimer(refreshBudget);
          const result = { loaded, readingPostflight };
          if (epoch !== requestEpoch || signal?.aborted) return "superseded";
          const browserRoute = currentRoute();
          if (
            browserRoute.kind === "invalid" ||
            formatChangeInspectorRoute(browserRoute) !==
              formatChangeInspectorRoute(route) ||
            !sameProfileGeneration(staged.profile, result.readingPostflight)
          ) {
            throw new ChangeInspectorGenerationChanged();
          }
          acceptedReading = result.loaded;
        }
      }
      if (credentialSessionChanged(credentialVersion)) {
        throw new ChangeInspectorSessionChanged();
      }
      if (origin === "route" && hasExactReading) {
        const requestedReading = readingKey(
          route,
          changes.projectionStamp,
          credentialVersion,
        );
        if (visibleReading !== requestedReading) {
          // Never paint a detail from the prior generation beside a newly
          // published list. loadReading will replace this loading state only
          // after its exact document passes the same-generation postflight.
          reading = null;
          readingRefusal = null;
        }
      } else if (refreshesExactReading) {
        reading = acceptedReading;
        readingRefusal = null;
        visibleReading = acceptedReadingKey;
      }
      const publication = state.publish(staged, credentialVersion);
      fallbackValidated = access === "authoritative";
      recoveryError = null;
      showAcceptedPublication(publication.transition, origin);
      if (route.kind === "timeline" && history !== null) {
        timelineMonitor.observe(route, history);
      }
      visibleRequest = request;
      visibleAccess = access;
      visiblePageRequests = pageRequests;
      visibleHistoryFilters =
        (route.kind === "timeline" || route.kind === "event") &&
        history !== null
          ? eventHistoryFilters(route.historyQuery)
          : "";
      paint(pollDraft);
      if (access === "authoritative" || recoveryStatus !== null)
        void refreshRecoveryStatus();
      if (!refreshesExactReading && !holdsManualReadingRetry) {
        await loadReading(
          route,
          changes.projectionStamp,
          epoch,
          retryBudget,
          pollDraft,
          origin,
          credentialVersion,
        );
      }
      return "published";
    } catch (error) {
      if (epoch !== requestEpoch) return "superseded";
      const timedOut = generationAttempt?.signal.reason === "generation_budget";
      if (signal?.aborted && !timedOut) return "superseded";
      // Cancel unfinished siblings before retry, refusal, or connection presentation.
      generationAttempt?.abort("superseded");
      generationAttempt?.dispose();
      if (timedOut) {
        generationNeedsRetry = true;
        retireSemanticState();
        if (getConnectionSnapshot().connection === "connecting") {
          markRequestFailure("unreachable");
        }
        setRefreshState("degraded");
        const timeout = new ChangeInspectorTimeout(
          "generation loading timed out",
        );
        renderChangeInspectorRefusal(timeout);
        observeRecoveryFailure(timeout);
        return "failed";
      }
      const sessionChanged =
        error instanceof ChangeInspectorSessionChanged && origin === "route";
      if (
        ((error instanceof ChangeInspectorPageFailure &&
          (error.code === "stale_projection" ||
            error.code === "moving_journal")) ||
          error instanceof ChangeInspectorGenerationChanged ||
          sessionChanged) &&
        consumeProjectionRetry(retryBudget)
      ) {
        if (sessionChanged) revalidateIdentityForCurrentSession();
        retireSemanticState();
        paint(pollDraft);
        return loadGeneration(
          route,
          retryBudget,
          pollDraft,
          origin,
          parentSignal,
          false,
        );
      }
      retireSemanticState();
      showPollFailure();
      renderChangeInspectorRefusal(error);
      observeRecoveryFailure(error);
      return "failed";
    } finally {
      generationAttempt?.dispose();
      refreshAttempt?.dispose();
      if (refreshPendingToken !== null) {
        if (pendingReading?.token === refreshPendingToken) {
          pendingReading = null;
        }
        releaseQueuedPoll();
      }
    }
  };

  reloadSelectedAccess = () => {
    const route = currentRoute();
    if (route.kind === "invalid") return;
    void loadGeneration(
      route,
      newProjectionRetryBudget(),
      null,
      "recovery",
    ).finally(() => {
      recoveryPending = null;
      renderRecovery();
    });
  };
  selectRecoveryAccess = (next) => {
    if (access === next || recoveryPending !== null) return;
    recoveryPending = next === "authoritative" ? "fallback" : "derived";
    access = next;
    fallbackValidated = false;
    advanceRequestEpoch();
    retireSemanticState();
    paint();
    reloadSelectedAccess();
  };

  const onRoute = async (): Promise<void> => {
    generationNeedsRetry = false;
    // Lightweight panels are transient chrome for the route being inspected.
    // Dismiss them without restoring focus before route focus management runs;
    // otherwise a hash-only navigation can leave a high-z-index panel covering
    // the newly selected Change or exact Revision.
    filterDisclosure?.close();
    viewDisclosure?.close();
    // Capability credentials are startup/transport state, never part of the
    // strict Change route grammar. A pasted same-origin capability can be a
    // hash-only navigation, so consume and scrub it on every route transition
    // before parsing semantic URL state.
    const capability = bootstrapCapability();
    const route = parseChangeInspectorRoute(
      capability.cleanedHash || "#/timeline",
    );
    // Every URL intent, including same-query detail/focus navigation, owns a
    // new read epoch. An older detail request may still finish, but it may not
    // restart a generation for the route the user has already left.
    advanceRequestEpoch();
    state.setRoute(route);
    if (route.kind === "invalid") {
      retireSemanticState();
      paint();
      return;
    }
    let request: string;
    let pageRequests: ReturnType<typeof generationPageRequests>;
    try {
      request = requestKey(route);
      pageRequests = generationPageRequests(route);
    } catch (error) {
      state.clearGeneration();
      renderChangeInspectorRefusal(error);
      return;
    }
    // A history page already publishes both companion lenses atomically.
    // Reuse only their matching request identities in the same credential
    // session. Exact document/postflight validation still belongs to
    // loadReading; returning to history retains its existing reload path.
    const generation = state.snapshot().generation;
    const matchesRequest =
      route.kind === "timeline" || route.kind === "event"
        ? request === visibleRequest
        : pageRequests.changes === visiblePageRequests?.changes &&
          pageRequests.attention === visiblePageRequests?.attention;
    if (
      generation !== null &&
      visibleAccess === access &&
      matchesRequest &&
      state.matchesPublishedProfile(
        generation.profile,
        sessionCredentialVersion(),
      )
    ) {
      if (route.kind !== "timeline" && route.kind !== "event") {
        visibleRequest = request;
        visibleHistoryFilters = "";
      }
      await loadReading(
        route,
        generation.changes.projectionStamp,
        requestEpoch,
        newProjectionRetryBudget(),
      );
      paint();
    } else {
      retireSemanticState();
      paint();
      await loadGeneration(route, newProjectionRetryBudget());
    }
  };
  routeListener = () => {
    void onRoute();
  };
  window.addEventListener("hashchange", routeListener);
  const readIdentity = async (
    reportConnection: boolean,
  ): Promise<CredentialedInspectorIdentity | null> => {
    for (let attempt = 0; attempt < 2; attempt += 1) {
      const credentialVersion = sessionCredentialVersion();
      try {
        const identity = decodeInspectorIdentity(
          await withinTimeout(
            fetchChangeInspectorJSON("/api/identity", { reportConnection }),
            IDENTITY_TIMEOUT_MS,
            "Inspector identity timed out",
          ),
        );
        if (!isCurrentComposition()) return null;
        if (sessionCredentialVersion() === credentialVersion) {
          return { identity, credentialVersion };
        }
      } catch {
        if (
          !isCurrentComposition() ||
          sessionCredentialVersion() === credentialVersion
        ) {
          return null;
        }
      }
    }
    return null;
  };
  let verifiedIdentityCredentialVersion: number | null = null;
  let identityHydration: Promise<void> | null = null;
  const hydrateIdentity = (): Promise<void> => {
    if (identityHydration !== null) return identityHydration;
    const operation = (async () => {
      const verified = await readIdentity(false);
      if (verified === null || !isCurrentComposition()) return;
      verifiedIdentityCredentialVersion = verified.credentialVersion;
      const next = state.publishIdentity(
        verified.identity,
        verified.credentialVersion,
      );
      renderChangeInspectorIdentity(next.identity ?? null);
    })();
    identityHydration = operation.finally(() => {
      identityHydration = null;
    });
    return identityHydration;
  };
  revalidateIdentityForCurrentSession = () => {
    if (verifiedIdentityCredentialVersion === sessionCredentialVersion()) {
      return;
    }
    void hydrateIdentity();
  };
  const reloadCurrent = async (): Promise<void> => {
    generationNeedsRetry = false;
    const route = currentRoute();
    if (route.kind === "invalid") {
      await onRoute();
      return;
    }
    const verified = await readIdentity(true);
    if (verified === null || !isCurrentComposition()) {
      showPollFailure();
      return;
    }
    const identity = verified.identity;
    verifiedIdentityCredentialVersion = verified.credentialVersion;
    const prior = state.snapshot();
    const continuesSession =
      prior.identity !== null &&
      prior.identity !== undefined &&
      prior.identity.storeIdentity === identity.storeIdentity &&
      prior.identity.contextIdentity === identity.contextIdentity;
    const mustRetireGeneration = prior.generation !== null && !continuesSession;
    if (!continuesSession) {
      access = "derived";
      fallbackValidated = false;
    }
    if (mustRetireGeneration) {
      retireSemanticState();
    }
    const next = state.publishIdentity(identity, verified.credentialVersion);
    if (mustRetireGeneration) paint();
    else renderChangeInspectorIdentity(next.identity ?? null);
    await loadGeneration(route, newProjectionRetryBudget(), null, "recovery");
  };
  configureConnectionActions({
    retry: reloadCurrent,
    reconnect: async () => {
      if (await requestReconnect()) await reloadCurrent();
    },
  });
  if (!connectionControlsInitialized) {
    initConnectionControls();
    connectionControlsInitialized = true;
  }
  const toggleTimelineMonitoring = () => {
    if (currentRoute().kind !== "timeline") return;
    if (timelineMonitor.toggle() !== null) paint();
  };
  const navigateTimelineBoundary = async (
    boundary: "first" | "last",
    route: Extract<ChangeInspectorRoute, { kind: "timeline" }>,
  ): Promise<Extract<ChangeInspectorRoute, { kind: "timeline" }> | null> => {
    const first = firstTimelineRoute(route);
    if (boundary === "first") {
      navigate(first);
      return first;
    }

    const retryBudget = newProjectionRetryBudget();
    const requestedRoute = formatChangeInspectorRoute(route);
    const traversalToken = Symbol("timeline-authority-traversal");
    try {
      for (;;) {
        const generation = state.snapshot().generation;
        // A parked monitor intentionally retains an older presentation window.
        // Global traversal, however, is an authority read and must be anchored
        // to the current staged generation or its first fetched page will appear
        // to cross generations and refuse forever while the monitor is parked.
        const anchor = generation?.history;
        if (generation === null || anchor === null || anchor === undefined) {
          return null;
        }
        const epoch = advanceRequestEpoch();
        pendingAuthorityTraversal = { token: traversalToken, epoch };
        try {
          const preflight = decodeReaderProfile(
            await fetchEntryJSON("/api/v2/profile"),
          );
          if (
            epoch !== requestEpoch ||
            currentRoute().kind === "invalid" ||
            formatChangeInspectorRoute(
              currentRoute() as Exclude<
                ChangeInspectorRoute,
                { kind: "invalid" }
              >,
            ) !== requestedRoute
          ) {
            return null;
          }
          if (!sameProfileGeneration(generation.profile, preflight)) {
            throw new ChangeInspectorGenerationChanged();
          }
          const tail = await traverseTimelineTail(
            route,
            anchor,
            async (query) => {
              const page = decodeEventHistory(
                await fetchEntryJSON(buildEventHistoryUrl(query)),
              );
              if (epoch !== requestEpoch) {
                throw new ChangeInspectorGenerationChanged();
              }
              return page;
            },
          );
          const postflight = decodeReaderProfile(
            await fetchEntryJSON("/api/v2/profile"),
          );
          if (
            epoch !== requestEpoch ||
            !sameProfileGeneration(generation.profile, postflight)
          ) {
            throw new ChangeInspectorGenerationChanged();
          }
          navigate(tail.route);
          return tail.route;
        } catch (error) {
          if (epoch !== requestEpoch) return null;
          if (
            (error instanceof ChangeInspectorGenerationChanged ||
              (error instanceof ChangeInspectorPageFailure &&
                (error.code === "stale_projection" ||
                  error.code === "moving_journal"))) &&
            consumeProjectionRetry(retryBudget)
          ) {
            await loadGeneration(route, retryBudget);
            if (
              currentRoute().kind === "invalid" ||
              formatChangeInspectorRoute(
                currentRoute() as Exclude<
                  ChangeInspectorRoute,
                  { kind: "invalid" }
                >,
              ) !== requestedRoute
            ) {
              return null;
            }
            continue;
          }
          retireSemanticState();
          renderChangeInspectorRefusal(error);
          return null;
        }
      }
    } finally {
      if (pendingAuthorityTraversal?.token === traversalToken) {
        pendingAuthorityTraversal = null;
        releaseQueuedPoll();
      }
    }
  };
  prepareChangeInspectorShell({ navigate, toggleTimelineMonitoring });
  filterDisclosure = createDisclosure({
    container: "#filter-controls",
    trigger: "#filters-toggle",
    panel: "#filters-panel",
  });
  viewDisclosure = createDisclosure({
    container: "#view-controls",
    trigger: "#view-toggle",
    panel: "#view-panel",
  });
  interaction = installChangeInspectorInteraction({
    navigate,
    replace,
    navigateTimelineBoundary,
    revealTimelineEvent: revealChangeInspectorTimelineEvent,
    toggleTimelineMonitoring,
    parkTimelineMonitoring,
    expandTimelineGroup: (groupKey) =>
      setChangeInspectorTimelineGroupExpanded(groupKey, true),
    collapseTimelineGroup: (groupKey) =>
      setChangeInspectorTimelineGroupExpanded(groupKey, false),
  });
  interactionStop = interaction.stop;
  filterInput = document.querySelector<HTMLInputElement>("#filter-text");
  const suggestionList = document.querySelector<HTMLElement>(
    "#filter-suggestions",
  );
  if (filterInput !== null && suggestionList !== null) {
    searchController = installChangeInspectorSearch({
      input: filterInput,
      list: suggestionList,
      readContext: () => {
        const snapshot = state.snapshot();
        const route = snapshot.route;
        const browserRoute = currentRoute();
        const routeKey =
          browserRoute.kind === "invalid"
            ? `invalid:${location.hash}`
            : formatChangeInspectorRoute(browserRoute);
        if (route.kind === "invalid") {
          return {
            surface: "change-timeline",
            completion: null,
            committedQuery: "",
            queryNotices: [],
            routeDiagnostic: snapshot.diagnostic,
            routeKey,
          };
        }
        const timelineRoute =
          route.kind === "timeline" || route.kind === "event";
        const history = timelineRoute ? snapshot.generation?.history : null;
        return {
          surface: timelineRoute ? "change-timeline" : "plain",
          completion: history?.completion ?? null,
          committedQuery: timelineRoute
            ? (route.historyQuery.q ?? "")
            : (route.query.q ?? ""),
          queryNotices: history?.queryNotices ?? [],
          routeDiagnostic: snapshot.diagnostic,
          routeKey,
        };
      },
      applyQuery: (query) => {
        const route = currentRoute();
        const base =
          route.kind === "invalid"
            ? { kind: "timeline" as const, historyQuery: {} }
            : route;
        if (base.kind === "timeline" || base.kind === "event") {
          replace({
            kind: "timeline",
            historyQuery: {
              ...base.historyQuery,
              after: undefined,
              at: undefined,
              q: query,
            },
          });
          return;
        }
        replace({
          ...base,
          query: {
            ...base.query,
            after: undefined,
            q: query,
          },
        } as Exclude<ChangeInspectorRoute, { kind: "invalid" }>);
      },
      focusTimeline: () => {
        const timeline = document.querySelector<HTMLElement>("#timeline");
        if (timeline !== null) {
          pendingTimelineSearchFocus = false;
          timeline.focus({ preventScroll: true });
          return;
        }
        const route = currentRoute();
        pendingTimelineSearchFocus =
          route.kind === "timeline" || route.kind === "event";
      },
    });
  }
  const initialRouteLoad = onRoute();
  void hydrateIdentity();
  await initialRouteLoad;
  if (!isCurrentComposition()) return;
  if (options.poll !== false) {
    let pollRequested = false;
    let pollRunning = false;
    let pollActive = true;
    let pollDelayMs = POLL_HEALTHY_INTERVAL_MS;
    const schedulePoll = (delayMs: number): void => {
      if (!pollActive) return;
      if (pollTimer !== null) clearTimeout(pollTimer);
      pollTimer = setTimeout(() => {
        pollTimer = null;
        requestPoll();
      }, delayMs);
    };
    const drainPoll = (): void => {
      if (!pollActive || pollRunning || !pollRequested) return;
      const route = currentRoute();
      if (route.kind === "invalid") {
        pollRequested = false;
        schedulePoll(pollDelayMs);
        return;
      }
      if (
        activeGenerationAttempt !== null ||
        recoveryPending === "retry" ||
        (recoveryStatus?.child !== undefined &&
          recoveryStatus.rebuildInFlight) ||
        generationNeedsRetry ||
        pendingAuthorityTraversal?.epoch === requestEpoch
      ) {
        pollRequested = false;
        schedulePoll(pollDelayMs);
        return;
      }
      const generation = state.snapshot().generation;
      if (
        route.kind !== "lens" &&
        route.kind !== "timeline" &&
        route.kind !== "event" &&
        generation !== null &&
        pendingReading?.key ===
          readingKey(
            route,
            generation.changes.projectionStamp,
            sessionCredentialVersion(),
          )
      ) {
        pollRequested = false;
        schedulePoll(pollDelayMs);
        return;
      }
      pollRequested = false;
      pollRunning = true;
      const controller = new AbortController();
      const operation = loadGeneration(
        route,
        newProjectionRetryBudget(),
        capturePollFilterDraft(),
        "poll",
        controller.signal,
        !pollRequiresFullValidation,
      );
      activePollCycleController = controller;
      const pollEpoch = requestEpoch;
      let outcome: GenerationLoadOutcome = "superseded";
      const failPoll = (error: unknown): void => {
        retireSemanticState();
        showPollFailure();
        renderChangeInspectorRefusal(error);
        observeRecoveryFailure(error);
        outcome = "failed";
      };
      void withinTimeout(
        operation,
        POLL_CYCLE_TIMEOUT_MS,
        "Change generation poll timed out",
      )
        .then((result) => {
          outcome = result;
        })
        .catch((error) => {
          if (error instanceof ChangeInspectorTimeout) {
            if (isCurrentComposition() && requestEpoch === pollEpoch) {
              controller.abort("superseded");
              advanceRequestEpoch();
              failPoll(error);
            }
            return;
          }
          if (isCurrentComposition() && requestEpoch === pollEpoch) {
            failPoll(error);
          }
        })
        .finally(() => {
          if (activePollCycleController === controller) {
            activePollCycleController = null;
          }
          if (outcome === "failed") {
            pollRequiresFullValidation = true;
            pollDelayMs = Math.min(pollDelayMs * 2, POLL_BACKOFF_CAP_MS);
          } else if (outcome === "published") {
            pollRequiresFullValidation = false;
            pollDelayMs = POLL_HEALTHY_INTERVAL_MS;
          } else if (outcome === "quiet") {
            pollDelayMs = POLL_HEALTHY_INTERVAL_MS;
          }
          pollRunning = false;
          schedulePoll(pollDelayMs);
        });
    };
    const requestPoll = (): void => {
      pollRequested = true;
      drainPoll();
    };
    releaseQueuedPoll = () => {
      if (!pollActive) return;
      if (pollTimer !== null) clearTimeout(pollTimer);
      pollTimer = null;
      pollRequested = false;
      if (!pollRunning) schedulePoll(pollDelayMs);
    };
    pollCoordinatorStop = () => {
      pollActive = false;
      pollRequested = false;
      if (pollTimer !== null) clearTimeout(pollTimer);
      pollTimer = null;
      activePollCycleController?.abort("stopped");
      activePollCycleController = null;
    };
    schedulePoll(pollDelayMs);
  }
}
