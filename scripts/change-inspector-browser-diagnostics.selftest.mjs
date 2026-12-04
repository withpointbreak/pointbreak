import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { runInNewContext } from "node:vm";

import {
	BrowserDiagnosticFailure,
	createBrowserDiagnostics,
} from "./change-inspector-browser-diagnostics.mjs";
import { publishPassingManifest } from "./change-inspector-browser-manifest.mjs";

const context = () => ({
	route: "http://127.0.0.1:4173/#/changes",
	viewport: { width: 1440, height: 1000 },
	screenshot: "screenshots/wide-changes.png",
	log: "logs/browser-gate.log",
});

const currentDerivedAccessStatus = {
	schema: "pointbreak.inspect-derived-access-status",
	version: 1,
	active: true,
	actions: [],
	servingCurrent: false,
	child: {
		epoch: 1,
		state: "completed",
		operation: null,
		requestId: null,
		observationOnly: true,
		observationPending: false,
		lastCompletedOperation: null,
		lastCompletedRequestId: null,
		lastCompletedKind: null,
		lastCompletedOutcome: null,
	},
	availability: "current",
	rebuildInFlight: false,
	rebuildPaused: false,
};

class FakePage {
	#listeners = new Map();
	#timerWaiters = [];
	#url;

	constructor(url = "http://127.0.0.1:4173/#/") {
		this.#url = url;
		this.main = new FakeFrame(() => this.#url);
	}

	on(name, listener) {
		const listeners = this.#listeners.get(name) ?? [];
		listeners.push(listener);
		this.#listeners.set(name, listeners);
	}

	off(name, listener) {
		const listeners = this.#listeners.get(name) ?? [];
		this.#listeners.set(
			name,
			listeners.filter((candidate) => candidate !== listener),
		);
	}

	listenerCount(name) {
		return (this.#listeners.get(name) ?? []).length;
	}

	emit(name, ...args) {
		for (const listener of this.#listeners.get(name) ?? []) listener(...args);
	}

	waitForEvent(name, predicateOrOptions) {
		if (typeof predicateOrOptions !== "function") {
			this.lastWaitForTimeout = predicateOrOptions?.timeout;
			switch (this.waitForTimeoutMode) {
				case "reject":
					return Promise.reject(
						Object.assign(new Error("fake Page timer rejected"), {
							name: "TargetClosedError",
						}),
					);
				case "throw":
					throw new Error("fake Page timer threw");
			}
			return new Promise((resolve, reject) => {
				const waiter = { event: name, listener: null, reject };
				const listener = (value) => {
					const listeners = this.#listeners.get(name) ?? [];
					this.#listeners.set(
						name,
						listeners.filter((candidate) => candidate !== listener),
					);
					this.#timerWaiters = this.#timerWaiters.filter(
						(candidate) => candidate !== waiter,
					);
					resolve(value);
				};
				waiter.listener = listener;
				this.#timerWaiters.push(waiter);
				const listeners = this.#listeners.get(name) ?? [];
				listeners.push(listener);
				this.#listeners.set(name, listeners);
			});
		}
		return new Promise((resolve) => {
			const listener = (...args) => {
				if (!predicateOrOptions(...args)) return;
				const listeners = this.#listeners.get(name) ?? [];
				this.#listeners.set(
					name,
					listeners.filter((candidate) => candidate !== listener),
				);
				resolve(args[0]);
			};
			const listeners = this.#listeners.get(name) ?? [];
			listeners.push(listener);
			this.#listeners.set(name, listeners);
		});
	}

	mainFrame() {
		return this.main;
	}

	setUrl(url) {
		this.#url = url;
	}

	setMainFrame(frame) {
		this.main = frame;
	}

	url() {
		return this.#url;
	}

	pendingTimerWaits() {
		return this.#timerWaiters.length;
	}

	rejectTimerWait() {
		const waiter = this.#timerWaiters.shift();
		assert.ok(waiter, "expected a pending fake Page timer");
		const listeners = this.#listeners.get(waiter.event) ?? [];
		this.#listeners.set(
			waiter.event,
			listeners.filter((candidate) => candidate !== waiter.listener),
		);
		waiter.reject(
			Object.assign(new Error("deferred fake Page timer rejected"), {
				name: "TimeoutError",
			}),
		);
	}
}

class FakeFrame {
	constructor(url) {
		this.currentUrl = url;
	}

	url() {
		return this.currentUrl();
	}
}

class FakeRequest {
	constructor({
		url = "http://127.0.0.1:4173/api/v2/profile",
		method = "GET",
		resourceType = "fetch",
		frame,
		frameUnavailable = false,
		navigation = false,
		redirectedFrom = null,
		failure = "net::ERR_ABORTED",
	} = {}) {
		this.requestUrl = url;
		this.requestMethod = method;
		this.requestResourceType = resourceType;
		this.requestFrame = frame;
		this.frameUnavailable = frameUnavailable;
		this.navigation = navigation;
		this.redirectSource = redirectedFrom;
		this.failureText = failure;
	}

	failure() {
		return this.failureText === null ? null : { errorText: this.failureText };
	}

	frame() {
		if (this.frameUnavailable) throw new Error("request has no frame");
		return this.requestFrame;
	}

	isNavigationRequest() {
		return this.navigation;
	}

	method() {
		return this.requestMethod;
	}

	redirectedFrom() {
		return this.redirectSource;
	}

	resourceType() {
		return this.requestResourceType;
	}

	url() {
		return this.requestUrl;
	}
}

class FakeResponse {
	constructor(request, status = 200) {
		this.sourceRequest = request;
		this.responseStatus = status;
	}

	request() {
		return this.sourceRequest;
	}

	status() {
		return this.responseStatus;
	}

	url() {
		return this.sourceRequest.url();
	}
}

class ManualTimers {
	#nextId = 1;
	#timers = new Map();

	constructor() {
		this.now = 0;
	}

	clearTimeout = (id) => {
		this.#timers.delete(id);
	};

	setTimeout = (callback, delayMs) => {
		const id = this.#nextId;
		this.#nextId += 1;
		this.#timers.set(id, { at: this.now + delayMs, callback });
		return id;
	};

	advanceTo(value, { run = true } = {}) {
		this.now = value;
		if (run) this.flushDue();
	}

	flushDue() {
		for (;;) {
			const due = [...this.#timers.entries()]
				.filter(([, timer]) => timer.at <= this.now)
				.sort(([leftId, left], [rightId, right]) =>
					left.at === right.at ? leftId - rightId : left.at - right.at,
				)[0];
			if (!due) return;
			const [id, timer] = due;
			this.#timers.delete(id);
			timer.callback();
		}
	}
}

async function renderBrowserProgram(config) {
	let source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	for (const [marker, replacement] of [
		[
			"__POINTBREAK_BROWSER_DIAGNOSTIC_FAILURE__",
			BrowserDiagnosticFailure.toString(),
		],
		["__POINTBREAK_BROWSER_DIAGNOSTICS__", createBrowserDiagnostics.toString()],
		["__POINTBREAK_CHANGE_BROWSER_CONFIG__", config],
	]) {
		assert.ok(source.includes(marker), `missing browser marker ${marker}`);
		source = source.replace(marker, replacement);
	}
	return source;
}

async function runD70BrowserSelftest(hook, diagnosticConsole = console) {
	const source = await renderBrowserProgram(
		'({mode: "full", server: {baseUrl: "http://127.0.0.1:4173"}, __pointbreakD70Selftest: selftestHook})',
	);
	const programOrResult = new Function("selftestHook", "console", `return (${source}\n);`)(
		hook, diagnosticConsole,
	);
	return typeof programOrResult === "function"
		? await programOrResult(new FakePage())
		: await programOrResult;
}

test("D83 binds only exact client route-dispatch supersession across the closed read set", async () => {
	await runD70BrowserSelftest(async (helpers) => {
		const base = "http://127.0.0.1:4173";
		const sourceHash = "#/changes/change%3Ac/revisions/rev%3Ar?artifactHash=sha256%3Aa";
		const targetHash = "#/changes?limit=100&order=change_id_asc";
		const exact = "/api/v2/changes/change%3Ac/revisions/rev%3Ar?artifactHash=sha256%3Aa";
		const token = "00000000-0000-4000-8000-000000000001:1";
		const header = "x-pointbreak-browser-provenance";
		const provenance = () => ({
			sourceHash, sourceGeneration: 2, signalBearing: true,
			reason: "superseded", abortHash: targetHash, abortGeneration: 3,
			dispatchOpen: true,
		});
		const verifier = await readFile(new URL("./change-inspector-browser-verify.mjs", import.meta.url), "utf8");
		const baseBranch = verifier.slice(verifier.indexOf('if (config.mode === "shakedown")'));
		const tailStart = baseBranch.indexOf("await settleResponseInspections();");
		const tailEnd = baseBranch.indexOf("recordCurrentFocusedRequestHealth();") + "recordCurrentFocusedRequestHealth();".length;
		const teardown = verifier.slice(verifier.indexOf("const teardownSection = async"), verifier.indexOf("\n\t// The instrumented bootstrap"));
		const accounting = new Function("scope", `with (scope) { return (async () => {
			${teardown}
			await diagnostics.section("base accounting", { run: async () => { ${baseBranch.slice(tailStart, tailEnd)}
		})(); }`);
		const replay = async (options = {}) => {
			const page = new FakePage(`${base}/${sourceHash}`);
			const failures = [];
			const timers = new ManualTimers();
			page.evaluate = options.lookup ?? (async () => options.provenance ?? provenance());
			if (options.noEvaluate) delete page.evaluate;
			const lifecycle = helpers.createProfileRequestLifecycle({
				page, primaryBaseUrl: base, now: () => timers.now,
				setTimer: timers.setTimeout, clearTimer: timers.clearTimeout,
				onRequestFailure: (failure) => failures.push(failure),
			});
			const request = new FakeRequest({
				url: options.url ?? `${base}${exact}`, frame: options.subframe ? {} : page.mainFrame(),
				method: options.method ?? "GET", resourceType: options.resourceType ?? "fetch",
				failure: options.error ?? "net::ERR_ABORTED",
			});
			request.headers = () => ({ [header]: options.token ?? token });
			if (options.noToken) request.headers = () => ({});
			if (!options.unrecorded) page.emit("request", request);
			if (options.duplicateToken) {
				const duplicate = new FakeRequest({ frame: page.mainFrame(), url: request.url() });
				duplicate.headers = request.headers;
				page.emit("request", duplicate);
			}
			if (options.responseFirst) page.emit("response", new FakeResponse(request));
			if (options.reload) page.emit("request", new FakeRequest({
				frame: page.mainFrame(), navigation: true, resourceType: "document",
			}));
			page.setUrl(`${base}/${options.target ?? targetHash}`);
			if (options.replaceFrame) page.setMainFrame(new FakeFrame(() => page.url()));
			if (!options.noTransition) page.emit("framenavigated", page.mainFrame());
			if (options.reload || options.dcl) page.emit("domcontentloaded");
			if (options.displaced) {
				page.setUrl(`${base}/#/attention`);
				page.emit("framenavigated", page.mainFrame());
				page.setUrl(`${base}/${targetHash}`);
				page.emit("framenavigated", page.mainFrame());
			}
			if (options.terminalElsewhere) page.setUrl(`${base}/#/attention`);
			page.emit("requestfailed", request);
			if (options.duplicateTerminal) page.emit("requestfailed", request);
			if (options.timeout) timers.advanceTo(5000);
			if (options.swapRequest) failures[0].request = {};
			const snapshot = () => helpers.createRequestHealthSnapshot({
				requestFailures: failures,
				isAdmissibleRequestFailure: () => false,
				isAdmissibleClientFailure: (failure) =>
					helpers.isAdmissibleClientSupersessionFailure?.(failure, lifecycle, base) ?? false,
			});
			const rejected = [];
			const expect = (condition, label) => { if (!condition) rejected.push(label); };
			let health;
			await accounting({
				page: { evaluate: async () => {} },
				requestLifecycleOwner: { isActive: () => true, active: () => lifecycle },
				diagnostics: { section: async (_name, section) => { await section.run(); await section.teardown(); } },
				settleResponseInspections: async () => {}, screenshot: async () => {}, expect,
				consoleErrors: [], serviceUnavailableResponses: [], pageErrors: [], requestFailures: failures,
				recordCurrentFocusedRequestHealth: () => {
					health = snapshot();
					helpers.recordFocusedRequestHealth({ diagnostics: { expect }, requestLifecycleFailures: [], requestHealth: health });
				},
			});
			assert.equal(rejected.length > 0, health.unexpectedRequestFailures.length > 0,
				"base mode must use joined shared admission, without a contradictory raw-failure assertion");
			return { page, lifecycle, failures, health, timers };
		};
		const joined = await replay({ lookup: () => new Promise((resolve) => setImmediate(() => resolve(provenance()))) });
		assert.equal(joined.health.unexpectedRequestFailures.length, 0, "base teardown must join a pending proof lookup");
		const first = await replay();
		assert.equal(first.health.unexpectedRequestFailures.length, 0,
			"attempt-11-shaped exact Revision cancellation must be admitted by production lifecycle health");

		const families = [
			["changes", "/api/v2/changes?limit=100&order=change_id_asc"],
			["changes", "/api/v2/changes?limit=100&order=activity_desc"],
			["attention", "/api/v2/attention?limit=100&order=change_id_asc"],
			["attention", "/api/v2/attention?limit=100&order=activity_desc"],
			["attention", "/api/v2/attention?limit=100&order=attention_wait"],
			["history", "/api/v2/history?limit=100&order=desc"],
			["change", "/api/v2/changes/change%3Ac"],
			["revision", exact],
			["resource", exact.replace("?", "/resource?")],
			["interdiff", "/api/v2/changes/change%3Ac/interdiff/rev%3Aa/rev%3Ab?fromArtifactHash=sha256%3Aa&toArtifactHash=sha256%3Ab"],
		];
		for (const [family, path] of families) {
			assert.equal(helpers.clientSupersessionEndpoint(`${base}${path}`, base), family);
			assert.equal((await replay({ url: `${base}${path}` })).health.unexpectedRequestFailures.length, 0, family);
		}
		assert.equal(
			helpers.clientSupersessionEndpoint(`${base}/api/v2/profile`, base),
			"profile",
		);
		const negatives = [
			["missing token", { noToken: true }], ["malformed token", { token: "bad" }],
			["duplicate token", { duplicateToken: true }], ["unknown token", { lookup: async () => null }],
			["absent evaluation", { noEvaluate: true }], ["failed lookup", { lookup: async () => { throw Error("lookup"); } }],
			["unsettled lookup", { lookup: () => new Promise(() => {}), timeout: true }],
			["unrecorded Request", { unrecorded: true }], ["different Request", { swapRequest: true }],
			["not outstanding", { responseFirst: true }], ["missing transition", { noTransition: true }],
			["same source target", { target: sourceHash }], ["displaced target", { displaced: true }],
			["terminal elsewhere", { terminalElsewhere: true }], ["subframe", { subframe: true }],
			["different main frame", { replaceFrame: true }], ["reload", { reload: true }],
			["document changed without root", { dcl: true }], ["duplicate terminal", { duplicateTerminal: true }],
			["wrong origin", { url: `http://127.0.0.1:4174${exact}` }],
			["POST", { method: "POST" }], ["document", { resourceType: "document" }],
			["other error", { error: "net::ERR_FAILED" }],
			["identity", { url: `${base}/api/identity` }],
			["wrong origin admitted order", { url: `http://127.0.0.1:4174/api/v2/attention?limit=100&order=attention_wait` }],
			["failed proof admitted order", { url: `${base}/api/v2/attention?limit=100&order=attention_wait`, provenance: { ...provenance(), dispatchOpen: false } }],
		];
		for (const reason of ["hard_budget", "postflight_budget", "refresh_expiry", "cancelled", "stopped", "unknown"]) {
			negatives.push([reason, { provenance: { ...provenance(), reason } }]);
		}
		for (const [name, field, value] of [
			["signal-less", "signalBearing", false], ["outside dispatch", "dispatchOpen", false],
			["source inequality", "sourceHash", "#/attention"], ["abort inequality", "abortHash", "#/attention"],
			["poll timeout at source", "abortHash", sourceHash], ["skipped generation", "abortGeneration", 4],
			["missing generation", "sourceGeneration", null],
		]) negatives.push([name, { provenance: { ...provenance(), [field]: value } }]);
		for (const [name, options] of negatives) {
			const result = await replay(options);
			assert.ok(result.health.unexpectedRequestFailures.length > 0, name);
			assert.equal(result.timers.now <= 5000, true);
		}
		assert.equal(helpers.isAdmissibleClientSupersessionFailure(first.failures[0], (await replay()).lifecycle, base), false, "different lifecycle");
		for (const path of [
			"/api/identity", "/api/v2/changes-extra", "/api/v2/changes/",
			"/api/v2/changes?limit=101&order=change_id_asc", "/api/v2/changes?limit=100&order=desc",
			"/api/v2/changes?limit=100&order=attention_wait", "/api/v2/changes?limit=100&order=asc",
			"/api/v2/attention?limit=100", "/api/v2/attention?limit=100&order=",
			"/api/v2/attention?limit=100&order=activity_desc&order=change_id_asc",
			"/api/v2/attention?limit=0&order=activity_desc", "/api/v2/attention?limit=100&order=unknown",
			"/api/v2/attention?limit=100&order=attention_wait&unknown=x",
			"/api/v2/attention?limit=100&order=attention_wait&topology=unknown",
			"/api/v2/changes?limit=100&order=change_id_asc&unknown=x",
			"/api/v2/history?limit=100&order=desc&at=a&after=b",
			"/api/v2/history?limit=100&order=desc&revision=r", "/api/v2/history?limit=100&order=no",
			`${exact}&artifactHash=b`, `${exact}&extra=x`, exact.split("?")[0],
			`${exact}#fragment`, "/api/v2/changes/c/revisions//resource?artifactHash=a",
			"/api/v2/changes/c/interdiff/a/b?fromArtifactHash=a",
		]) assert.equal(helpers.clientSupersessionEndpoint(`${base}${path}`, base), null, path);

		// Exercise the actual serialized browser function with isolated browser dependencies.
		const makeScope = (limit = 32) => {
			const listeners = [];
			const timers = new ManualTimers();
			const calls = [];
			const scope = {
				URL, Headers, Request, AbortSignal, crypto: { randomUUID: () => token.split(":")[0] },
				location: { href: `${base}/${sourceHash}` },
				setTimeout: timers.setTimeout, clearTimeout: timers.clearTimeout,
				addEventListener: (name, callback, options) => {
					assert.equal(name, "hashchange"); assert.equal(options.passive, true); listeners.push(callback);
				},
				fetch: function (...args) {
					let resolve, reject;
					const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
					calls.push({ args, promise, resolve, reject, receiver: this });
					return promise;
				},
			};
			const config = { primaryBaseUrl: base, recordLimit: limit };
			const content = helpers.clientAbortInitScript(config);
			assert.doesNotThrow(() => new Function(content));
			helpers.installClientAbortProvenanceBridge(scope, config);
			assert.equal(listeners.length, 1);
			const take = (value) => scope.__pointbreakClientAbortProvenance.take(value);
			const dispatch = (callback, hash = targetHash) => {
				scope.location.href = `${base}/${hash}`;
				const event = { currentTarget: scope, eventPhase: 2 };
				listeners[0](event);
				callback(); // The product's later listener in the same dispatch.
				event.currentTarget = null; event.eventPhase = 0;
			};
			return { scope, calls, timers, dispatch, take };
		};
		for (const [path, options] of [
			[`${base}${exact}`, {}], [`http://elsewhere.test${exact}`, { signal: new AbortController().signal }],
			[`${base}${exact}`, { method: "POST", signal: new AbortController().signal }],
		]) {
			const fixture = makeScope();
			options.headers = { Authorization: "Bearer test-only" };
			const promise = fixture.scope.fetch(path, options);
			assert.equal(promise, fixture.calls[0].promise);
			assert.equal(fixture.calls[0].args[0], path);
			assert.equal(fixture.calls[0].args[1], options, "ineligible options identity");
			fixture.calls[0].resolve({}); await promise;
		}
		const fixture = makeScope();
		const controller = new AbortController();
		const options = { method: "GET", signal: controller.signal, headers: { Authorization: "Bearer test-only" }, cache: "no-store", credentials: "omit", referrerPolicy: "no-referrer" };
		const promise = fixture.scope.fetch(exact, options);
		const call = fixture.calls[0];
		assert.equal(promise, call.promise);
		assert.equal(call.receiver, fixture.scope);
		assert.equal(call.args[0], exact);
		for (const key of Object.keys(options).filter((key) => key !== "headers")) assert.equal(call.args[1][key], options[key], key);
		assert.equal(call.args[1].headers.get("authorization"), "Bearer test-only");
		assert.deepEqual([...call.args[1].headers.keys()].sort(), ["authorization", header]);
		assert.deepEqual(options.headers, { Authorization: "Bearer test-only" });
		const actualToken = call.args[1].headers.get(header);
		assert.match(actualToken, /^[0-9a-f-]{36}:\d+$/);
		fixture.dispatch(() => controller.abort("superseded"));
		call.reject(Error("aborted")); await promise.catch(() => {});
		const observed = fixture.take(actualToken);
		assert.equal(observed.reason, "superseded"); assert.equal(observed.dispatchOpen, true);
		assert.equal(observed.abortGeneration, observed.sourceGeneration + 1);
		assert.equal(observed.abortHash, targetHash); assert.equal(observed.sourceHash, sourceHash);
		assert.equal((await replay({ provenance: observed })).health.unexpectedRequestFailures.length, 0,
			"actual bridge provenance is accepted by the production lifecycle");
		assert.equal(fixture.take(actualToken), null, "one-shot lookup");
		assert.equal(fixture.take("ffffffff-ffff-4fff-8fff-ffffffffffff:1"), null, "other document");
		const disabledSignal = makeScope();
		const requestInput = new Request(`${base}${exact}`, { signal: new AbortController().signal });
		const disabledOptions = { signal: null };
		const disabledPromise = disabledSignal.scope.fetch(requestInput, disabledOptions);
		assert.equal(disabledSignal.calls[0].args[0], requestInput);
		assert.equal(disabledSignal.calls[0].args[1], disabledOptions, "null disables the Request signal");
		disabledSignal.calls[0].resolve({}); await disabledPromise;
		for (const later of [false, true]) {
			const scope = makeScope(); const abort = new AbortController();
			const pending = scope.scope.fetch(exact, { signal: abort.signal });
			scope.dispatch(() => {});
			if (later) scope.timers.advanceTo(1);
			abort.abort("superseded");
			scope.calls[0].reject(Error("aborted")); await pending.catch(() => {});
			assert.equal(scope.take(scope.calls[0].args[1].headers.get(header)).dispatchOpen, false, "later task, including before cleanup callback");
		}
		for (const reject of [false, true]) {
			const scope = makeScope(); const controller = new AbortController();
			const pending = scope.scope.fetch(exact, { signal: controller.signal });
			const call = scope.calls[0];
			if (reject) call.reject(Error("network")); else call.resolve({});
			await pending.catch(() => {}); controller.abort("superseded");
			assert.equal(scope.take(call.args[1].headers.get(header)), null, "terminal cleanup");
		}
		const overflow = makeScope(1);
		for (let index = 0; index < 2; index += 1) {
			const controller = new AbortController();
			const pending = overflow.scope.fetch(exact, { signal: controller.signal });
			overflow.dispatch(() => controller.abort("superseded"));
			overflow.calls[index].reject(Error("abort")); await pending.catch(() => {});
		}
		assert.equal(overflow.take(token), null, "overflow invalidates even earlier records");
		const evidence = JSON.stringify(first.health);
		assert.equal(evidence.includes(token), false, "opaque correlation excluded from evidence");
		const combined = helpers.createRequestHealthSnapshot({
			requestFailures: first.failures,
			isAdmissibleRequestFailure: () => true,
			isAdmissibleClientFailure: () => true,
		});
		assert.equal(combined.unexpectedRequestFailures.length, 0, "exact Set union");
		const overProfileBound = helpers.createRequestHealthSnapshot({
			requestFailures: [first.failures[0], { ...first.failures[0] }],
			isAdmissibleRequestFailure: () => true, isAdmissibleClientFailure: () => true,
		});
		assert.equal(overProfileBound.profileSupersessionAdmissionWithinBound, false);
		assert.equal(overProfileBound.unexpectedRequestFailures.length, 2, "D83 cannot remove D69 bound members");
		const protocol = await readFile(new URL("../src/cli/inspect/web/src/change-protocol.ts", import.meta.url), "utf8");
		const reading = await readFile(new URL("../src/cli/inspect/web/src/change-inspector-reading.ts", import.meta.url), "utf8");
		const composition = await readFile(new URL("../src/cli/inspect/web/src/change-inspector.ts", import.meta.url), "utf8");
		assert.match(protocol, /return `\/api\/v2\/\$\{lens\}\?\$\{params\}`/);
		assert.match(protocol, /return `\/api\/v2\/history\?\$\{params\}`/);
		assert.equal((reading.match(/await fetchChangeInspectorJSON\(/g) ?? []).length, 4);
		assert.match(reading, /revisions\/\$\{encoded\(revision\.revisionId\)\}\?artifactHash=/);
		assert.match(reading, /revisions\/\$\{encoded\(revision\.revisionId\)\}\/resource\?artifactHash=/);
		assert.match(reading, /\/interdiff\/\$\{encoded\(route\.from\.revisionId\)\}\/\$\{encoded\(route\.to\.revisionId\)\}/);
		assert.match(composition, /fetchEntryJSON\(request, signal\)/);
		assert.deepEqual([...new Set(families.map(([name]) => name))].sort(), ["attention", "change", "changes", "history", "interdiff", "resource", "revision"]);
		const browser = await readFile(new URL("./change-inspector-browser-verify.mjs", import.meta.url), "utf8");
		assert.ok(browser.indexOf("await page.addInitScript(") < browser.indexOf("await page.goto(bootstrapUrl(config.server)"), "bridge precedes bootstrap");
		assert.match(browser, /const teardownSection = async[\s\S]*?settleClientFailureInspections\(\)/, "focused snapshots follow joined teardown");
		assert.match(browser, /await settleResponseInspections\(\);\n\tawait requestLifecycleOwner\.active\(\)\.settleClientFailureInspections\(\);\n\tconst deliberateTransitionResponses/, "final join stays outside the synchronous D82 source slice");
	});
});

test("profile admission requires exact Request binding and consecutive owned route events", async (t) => {
	await runD70BrowserSelftest(async (helpers) => {
		const base = "http://127.0.0.1:4173";
		const header = "x-pointbreak-browser-provenance";
		const runShape = async (sourceHash) => {
			const page = new FakePage(`${base}/${sourceHash}`);
			const timers = new ManualTimers();
			const failures = [];
			const listeners = [];
			const owner = helpers.createProfileRequestLifecycleActivationOwner({
				page,
				primaryBaseUrl: base,
				now: () => timers.now,
				setTimer: timers.setTimeout,
				clearTimer: timers.clearTimeout,
				onRequestFailure: (failure) => failures.push(failure),
			});
			owner.start();
			let request;
			let rejectFetch;
			const scope = {
				URL,
				Headers,
				Request,
				AbortSignal,
				AbortController: class TestAbortController extends AbortController {},
				Error: class RouteGenerationError extends Error {
					constructor() {
						super();
						this.stack = "Error\n    at advanceRequestEpoch\n    at onRoute";
					}
				},
				crypto: { randomUUID: () => "00000000-0000-4000-8000-000000000001" },
				location: { href: `${base}/${sourceHash}` },
				setTimeout: timers.setTimeout,
				clearTimeout: timers.clearTimeout,
				addEventListener: (name, listener, options) => {
					assert.equal(name, "hashchange");
					assert.equal(options.passive, true);
					listeners.push(listener);
				},
				fetch: (input, init) => {
					request = new FakeRequest({ url: input, frame: page.mainFrame() });
					request.headers = () => Object.fromEntries(new Headers(init?.headers));
					page.emit("request", request);
					return new Promise((_resolve, reject) => {
						rejectFetch = reject;
					});
				},
			};
			helpers.installClientAbortProvenanceBridge(scope, {
				primaryBaseUrl: base,
			});
			page.evaluate = async (_callback, token) =>
				scope.__pointbreakClientAbortProvenance.take(token);
			const dispatch = (oldHash, newHash, callback) => {
				scope.location.href = `${base}/${sourceHash}`;
				const event = {
					currentTarget: scope,
					eventPhase: 2,
					oldURL: `${base}/${oldHash}`,
					newURL: `${base}/${newHash}`,
				};
				listeners[0](event);
				callback();
				event.currentTarget = null;
				event.eventPhase = 0;
			};
			const controller = new scope.AbortController();
			const queuedHash = sourceHash.includes("/change%3A")
				? "#/changes?q=change%3Asha256%3Abb&topology=parallel_current&limit=100&order=change_id_asc"
				: "#/changes";
			let pending;
			dispatch("#/timeline", queuedHash, () => {
				pending = scope.fetch(`${base}/api/v2/profile`, {
					signal: controller.signal,
				});
			});
			const token = request.headers()[header];
			assert.match(token, /^[0-9a-f-]{36}:1$/);
			dispatch(queuedHash, sourceHash, () => {
				controller.abort("superseded");
			});
			rejectFetch(Error("aborted"));
			await pending.catch(() => {});
			page.emit("requestfailed", request);
			await owner.active().settleClientFailureInspections();
			const health = helpers.createRequestHealthSnapshot({
				requestFailures: failures,
				isAdmissibleRequestFailure: () => false,
				isAdmissibleClientFailure: (failure) =>
					helpers.isAdmissibleClientSupersessionFailure(
						failure,
						owner.active(),
						base,
					),
			});
			assert.equal(health.unexpectedRequestFailures.length, 0);
			assert.equal(health.clientSupersessionFailureEvidence.length, 1);
			const failure = failures[0];
			const proof = owner.active().clientSupersessionProof(failure);
			assert.equal(proof.sourceHash, sourceHash);
			assert.equal(proof.abortHash, sourceHash);
			assert.equal(proof.abortCaller, "route-generation");
			assert.equal(proof.sourceRouteEventKind, "hashchange");
			assert.equal(proof.sourceRouteEventLive, true);
			assert.equal(proof.sourceRouteEventNewHash, queuedHash);
			assert.equal(proof.abortRouteEventKind, "hashchange");
			assert.equal(proof.abortRouteEventOldHash, queuedHash);
			assert.equal(proof.abortRouteEventNewHash, sourceHash);
			assert.equal(proof.abortRouteEventOrdinal, proof.sourceRouteEventOrdinal + 1);
			assert.equal(proof.fetchTerminalAtAbort, "pending");
			assert.equal(proof.bodyTerminalAtAbort, "pending");
			assert.equal(proof.fetchTerminal, "fetch-reject-after-signal");
			assert.equal(proof.bodyTerminal, "pending");
			return { failure, proof };
		};

		for (const route of [
			"#/changes?limit=100&order=change_id_asc",
			"#/changes/change%3Asha256%3Aaa?limit=100&order=change_id_asc",
		]) {
			await t.test(route, async () => {
				const { failure, proof } = await runShape(route);
				for (const [name, mutate] of [
					["missing source event", (value) => { value.sourceRouteEventOrdinal = null; }],
					["same event", (value) => { value.abortRouteEventOrdinal = value.sourceRouteEventOrdinal; }],
					["event gap", (value) => { value.abortRouteEventOrdinal += 1; }],
					["outside dispatch", (value) => { value.dispatchOpen = false; }],
					["unattributed abort caller", (value) => { value.abortCaller = "unattributed"; }],
					["source event not live", (value) => { value.sourceRouteEventLive = false; }],
					["wrong source event kind", (value) => { value.sourceRouteEventKind = "replace-state"; }],
					["wrong abort event kind", (value) => { value.abortRouteEventKind = "replace-state"; }],
					["broken queued event chain", (value) => { value.abortRouteEventOldHash = "#/attention"; }],
					["watchdog", (value) => { value.reason = "hard_budget"; }],
					["unrelated abort", (value) => { value.reason = "cancelled"; }],
					["completed body", (value) => {
						value.bodyTerminalAtAbort = "resolved:text";
						value.bodyTerminal = "resolved:text";
					}],
					["response transport", (value) => { value.fetchTerminal = "response"; }],
					["wrong route event", (value) => { value.abortRouteEventNewHash = "#/attention"; }],
					["document boundary", (value) => { value.terminalDocumentGeneration += 1; }],
				]) {
					const candidate = structuredClone(proof);
					mutate(candidate);
					assert.equal(
						helpers.isAdmissibleClientSupersessionFailure(
							failure,
							{ clientSupersessionProof: () => candidate },
							base,
						),
						false,
						name,
					);
				}
			});
		}

		const runSettledRoute = async (routeKind) => {
			const sourceHash = routeKind === "hashchange"
				? "#/changes/change%3Asha256%3Aaa"
				: "#/changes?q=uncommitted+poll+draft&limit=100&order=change_id_asc";
			const targetHash = routeKind === "hashchange"
				? `${sourceHash}/revisions/rev%3Asha256%3Abb?artifactHash=sha256%3Acc`
				: "#/changes?q=Browser+scale+Change+1&limit=100&order=change_id_asc";
			const page = new FakePage(`${base}/#/changes?limit=100&order=change_id_asc`);
			const timers = new ManualTimers();
			const failures = [];
			const listeners = [];
			const owner = helpers.createProfileRequestLifecycleActivationOwner({
				page,
				primaryBaseUrl: base,
				now: () => timers.now,
				setTimer: timers.setTimeout,
				clearTimer: timers.clearTimeout,
				onRequestFailure: (failure) => failures.push(failure),
			});
			owner.start();
			let request;
			let rejectFetch;
			let abortStack = "Error\n    at advanceRequestEpoch\n    at onRoute";
			const scope = {
				URL,
				Headers,
				Request,
				AbortSignal,
				AbortController: class TestAbortController extends AbortController {},
				Error: class CapturedAbortError extends Error {
					constructor() {
						super();
						this.stack = abortStack;
					}
				},
				crypto: { randomUUID: () => "00000000-0000-4000-8000-000000000003" },
				location: { href: page.url() },
				history: {
					replaceState(_state, _title, next) {
						const nextUrl = new URL(next, scope.location.href).href;
						scope.location.href = nextUrl;
						page.setUrl(nextUrl);
						return "replace-result";
					},
				},
				setTimeout: timers.setTimeout,
				clearTimeout: timers.clearTimeout,
				addEventListener: (name, listener, options) => {
					assert.equal(name, "hashchange");
					assert.equal(options.passive, true);
					listeners.push(listener);
				},
				fetch: (input, init) => {
					request = new FakeRequest({ url: input, frame: page.mainFrame() });
					request.headers = () => Object.fromEntries(new Headers(init?.headers));
					page.emit("request", request);
					return new Promise((_resolve, reject) => { rejectFetch = reject; });
				},
			};
			helpers.installClientAbortProvenanceBridge(scope, { primaryBaseUrl: base });
			page.evaluate = async (_callback, token) =>
				scope.__pointbreakClientAbortProvenance.take(token);
			const navigate = (hash, onRoute = () => {}) => {
				if (routeKind === "replace-state") {
					assert.equal(scope.history.replaceState({}, "", hash), "replace-result");
					onRoute();
					return;
				}
				const oldURL = scope.location.href;
				const newURL = new URL(hash, oldURL).href;
				scope.location.href = newURL;
				page.setUrl(newURL);
				const event = { currentTarget: scope, eventPhase: 2, oldURL, newURL };
				listeners[0](event);
				onRoute();
				event.currentTarget = null;
				event.eventPhase = 0;
			};
			navigate(sourceHash);
			timers.flushDue();
			// Polls and reading postflights can start after the source route settles.
			const controller = new scope.AbortController();
			const pending = scope.fetch(`${base}/api/v2/profile`, { signal: controller.signal });
			const token = request.headers()[header];
			assert.match(token, /^[0-9a-f-]{36}:1$/);
			navigate(targetHash, () => controller.abort("superseded"));
			rejectFetch(Error("aborted"));
			await pending.catch(() => {});
			page.emit("requestfailed", request);
			await owner.active().settleClientFailureInspections();
			const failure = failures[0];
			const proof = owner.active().clientSupersessionProof(failure);
			assert.deepEqual(
				{
					sourceHash: proof.sourceHash,
					sourceKind: proof.sourceRouteEventKind,
					sourceNewHash: proof.sourceRouteEventNewHash,
					sourceLive: proof.sourceRouteEventLive,
					abortHash: proof.abortHash,
					abortCaller: proof.abortCaller,
					abortKind: proof.abortRouteEventKind,
					abortOldHash: proof.abortRouteEventOldHash,
					abortNewHash: proof.abortRouteEventNewHash,
					dispatchOpen: proof.dispatchOpen,
				},
				{
					sourceHash,
					sourceKind: routeKind,
					sourceNewHash: sourceHash,
					sourceLive: false,
					abortHash: targetHash,
					abortCaller: "route-generation",
					abortKind: routeKind,
					abortOldHash: sourceHash,
					abortNewHash: targetHash,
					dispatchOpen: true,
				},
			);
			assert.equal(proof.abortRouteEventOrdinal, proof.sourceRouteEventOrdinal + 1);
			assert.equal(proof.abortGeneration, proof.sourceGeneration + 1);
			assert.equal(
				helpers.isAdmissibleClientSupersessionFailure(failure, owner.active(), base),
				true,
			);
			const health = helpers.createRequestHealthSnapshot({
				requestFailures: failures,
				isAdmissibleRequestFailure: () => false,
				isAdmissibleClientFailure: (value) =>
					helpers.isAdmissibleClientSupersessionFailure(value, owner.active(), base),
			});
			assert.equal(health.unexpectedRequestFailures.length, 0);
			assert.equal(health.clientSupersessionFailureEvidence.length, 1);
			const boundRequest = failure.request;
			failure.request = new FakeRequest();
			assert.equal(owner.active().clientSupersessionProof(failure), null);
			failure.request = boundRequest;
			assert.equal(owner.active().clientSupersessionProof(failure), proof);
			for (const [name, mutate] of [
				["source event remained live", (value) => { value.sourceRouteEventLive = true; }],
				["source event kind mismatch", (value) => { value.sourceRouteEventKind = routeKind === "hashchange" ? "replace-state" : "hashchange"; }],
				["abort event kind mismatch", (value) => { value.abortRouteEventKind = routeKind === "hashchange" ? "replace-state" : "hashchange"; }],
				["unsupported event kinds", (value) => { value.sourceRouteEventKind = value.abortRouteEventKind = "popstate"; }],
				["source event did not establish source route", (value) => { value.sourceRouteEventNewHash = "#/attention"; }],
				["transition did not start at source route", (value) => { value.abortRouteEventOldHash = "#/attention"; }],
				["transition did not establish abort route", (value) => { value.abortRouteEventNewHash = "#/attention"; }],
				["transition retained the same route", (value) => { value.abortHash = value.sourceHash; value.abortRouteEventNewHash = value.sourceHash; value.terminalHash = value.sourceHash; }],
				["route event gap", (value) => { value.abortRouteEventOrdinal += 1; }],
				["abort outside live task", (value) => { value.dispatchOpen = false; }],
				["unattributed abort caller", (value) => { value.abortCaller = "unattributed"; }],
				["missing provenance", (value) => { value.lookupStatus = "unavailable"; }],
				["unrelated cancellation", (value) => { value.reason = "cancelled"; }],
				["timeout", (value) => { value.reason = "postflight_budget"; }],
				["document changed", (value) => { value.terminalDocumentGeneration += 1; }],
				["source mismatch", (value) => { value.observedSourceHash = "#/attention"; }],
				["destination mismatch", (value) => { value.terminalHash = "#/attention"; }],
				["generation gap", (value) => { value.abortGeneration += 1; }],
				["startup generation", (value) => { value.sourceGeneration = 0; value.abortGeneration = 1; }],
				["fetch already responded", (value) => { value.fetchTerminalAtAbort = "response"; }],
				["body already complete", (value) => { value.bodyTerminalAtAbort = "resolved:text"; }],
				["response instead of rejected fetch", (value) => { value.fetchTerminal = "response"; }],
			]) {
				const candidate = structuredClone(proof);
				mutate(candidate);
				assert.equal(
					helpers.isAdmissibleClientSupersessionFailure(
						failure,
						{ clientSupersessionProof: () => candidate },
						base,
					),
					false,
					name,
				);
			}

			navigate(sourceHash);
			timers.flushDue();
			const unrelatedController = new scope.AbortController();
			const unrelatedPending = scope.fetch(`${base}/api/v2/profile`, {
				signal: unrelatedController.signal,
			});
			const unrelatedRequest = request;
			const unrelatedRejectFetch = rejectFetch;
			timers.setTimeout(() => unrelatedController.abort("superseded"), 0);
			navigate(targetHash);
			abortStack = "Error\n    at advanceRequestEpoch\n    at unrelatedQueuedCallback";
			timers.flushDue();
			unrelatedRejectFetch(Error("aborted"));
			await unrelatedPending.catch(() => {});
			page.emit("requestfailed", unrelatedRequest);
			await owner.active().settleClientFailureInspections();
			const unrelatedFailure = failures.at(-1);
			const unrelatedProof = owner.active().clientSupersessionProof(unrelatedFailure);
			assert.equal(unrelatedProof.dispatchOpen, routeKind === "replace-state");
			assert.equal(unrelatedProof.abortCaller, "unattributed");
			assert.equal(
				helpers.isAdmissibleClientSupersessionFailure(
					unrelatedFailure,
					owner.active(),
					base,
				),
				false,
				"a previously queued callback cannot borrow route intent",
			);
		};
		await t.test("replaceState search route supersedes an active poll profile", () => runSettledRoute("replace-state"));
		await t.test("hashchange navigation supersedes a settled-route profile request", () => runSettledRoute("hashchange"));
		{
			const browser = await readFile(new URL("./change-inspector-browser-verify.mjs", import.meta.url), "utf8");
			const composition = await readFile(new URL("../src/cli/inspect/web/src/change-inspector.ts", import.meta.url), "utf8");
			const search = await readFile(new URL("../src/cli/inspect/web/src/change-inspector-search.ts", import.meta.url), "utf8");
			assert.match(browser, /await search\.fill\("uncommitted poll draft"\);[\s\S]*?waitForTimeout\(3500\)[\s\S]*?await search\.fill\("Browser scale Change 1"\)/);
			assert.match(search, /const SEARCH_DEBOUNCE_MS = 150;/);
			assert.match(search, /debounceTimer = setTimeout\([\s\S]*?applyNow\(value\)/);
			assert.match(composition, /const POLL_HEALTHY_INTERVAL_MS = 3_000;/);
			assert.match(composition, /history\.replaceState\(history\.state, "", hash\);\n\s*void onRoute\(\);/);
			assert.match(composition, /if \(abortPollCycle\) activePollCycleController\?\.abort\(reason\);/);
			assert.match(composition, /const epoch = advanceRequestEpoch\("superseded", origin !== "poll"\);/);
			assert.match(
				composition,
				/const onRoute = async \(\): Promise<void> => \{[\s\S]*?advanceRequestEpoch\(\);[\s\S]*?await loadGeneration\(route, newProjectionRetryBudget\(\)\);[\s\S]*?\n  \};/,
				"onRoute must synchronously advance the request epoch before its later generation load",
			);
		}

		const timers = new ManualTimers();
		const listeners = [];
		let bodyController;
		const response = new Response(
			new ReadableStream({
				start(controller) {
					bodyController = controller;
				},
			}),
		);
		const scope = {
			URL,
			Headers,
			Request,
			AbortSignal,
			crypto: { randomUUID: () => "00000000-0000-4000-8000-000000000002" },
			location: { href: `${base}/#/changes?limit=100&order=change_id_asc` },
			setTimeout: timers.setTimeout,
			clearTimeout: timers.clearTimeout,
			addEventListener: (_name, listener) => listeners.push(listener),
			fetch: () => Promise.resolve(response),
		};
		helpers.installClientAbortProvenanceBridge(scope, { primaryBaseUrl: base });
		const event = (oldHash, newHash, callback) => {
			const value = {
				currentTarget: scope,
				eventPhase: 2,
				oldURL: `${base}/${oldHash}`,
				newURL: `${base}/${newHash}`,
			};
			listeners[0](value);
			callback();
			value.currentTarget = null;
			value.eventPhase = 0;
		};
		const controller = new AbortController();
		let completed;
		event("#/timeline", "#/changes?limit=100&order=change_id_asc", () => {
			completed = scope.fetch(`${base}/api/v2/profile`, {
				signal: controller.signal,
			});
		});
		const completedResponse = await completed;
		const completedToken = completedResponse === response
			? "00000000-0000-4000-8000-000000000002:1"
			: null;
		const completedBody = completedResponse.text();
		bodyController.enqueue(new TextEncoder().encode("{}"));
		bodyController.close();
		await completedBody;
		await Promise.resolve();
		event(
			"#/changes?limit=100&order=change_id_asc&route-event=old",
			"#/changes?limit=100&order=change_id_asc",
			() => controller.abort("superseded"),
		);
		const late = scope.__pointbreakClientAbortProvenance.take(completedToken);
		assert.equal(late.fetchTerminal, "response");
		assert.equal(late.bodyTerminal, "resolved:text");
		assert.equal(late.fetchTerminalAtAbort, "response");
		assert.equal(late.bodyTerminalAtAbort, "resolved:text");
		assert.equal(
			helpers.isAdmissibleClientSupersessionFailure(
				{
					retired: false,
					method: "GET",
					resourceType: "fetch",
					error: "net::ERR_ABORTED",
					url: `${base}/api/v2/profile`,
				},
				{
					clientSupersessionProof: () => ({
						...late,
						lookupStatus: "complete",
						observedSourceHash: late.sourceHash,
						terminalHash: late.abortHash,
						documentGeneration: 0,
						terminalDocumentGeneration: 0,
					}),
				},
				base,
			),
			false,
			"a late signal after completed body cannot qualify as failed transport",
		);
		const nonProfileFailure = {
			retired: false,
			method: "GET",
			resourceType: "fetch",
			error: "net::ERR_ABORTED",
			url: `${base}/api/v2/changes?limit=100&order=change_id_asc`,
		};
		assert.equal(
			helpers.isAdmissibleClientSupersessionFailure(
				nonProfileFailure,
				{
					clientSupersessionProof: () => ({
						lookupStatus: "complete",
						signalBearing: true,
						reason: "superseded",
						documentGeneration: 0,
						terminalDocumentGeneration: 0,
						dispatchOpen: true,
						sourceGeneration: 1,
						abortGeneration: 2,
						sourceHash: "#/changes?limit=100&order=change_id_asc",
						observedSourceHash: "#/changes?limit=100&order=change_id_asc",
						abortHash: "#/timeline?limit=100&order=desc",
						targetHash: "#/timeline?limit=100&order=desc",
						terminalHash: "#/timeline?limit=100&order=desc",
						abortRouteEventKind: "replace-state",
					}),
				},
				base,
			),
			false,
			"replaceState observation cannot widen non-profile admission",
		);
	});
});

test("both Timeline exact-event journeys retain the noninteractive title target", async () => {
	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	assert.equal(
		(browser.match(/const (?:eventTitle|narrowEventTitle) = (?:eventRows|narrowEventRows)\.first\(\)\.locator\("\.title"\);/g) ?? []).length,
		2,
		"both proven Timeline title targets must survive final assembly",
	);
	assert.equal(browser.includes("await eventRows.first().click();"), false);
	assert.equal(browser.includes("await narrowEventRows.first().click();"), false);
	assert.match(browser, /await eventTitle\.click\(\);[\s\S]*?await waitForExactTimelineEvent\(eventId\);/);
	assert.match(browser, /await narrowEventTitle\.click\(\);[\s\S]*?waitForExactTimelineEvent\(narrowEventId\);/);
});

test("request failure attribution composes the actual fetch bridge and lifecycle without widening admission", async (t) => {
	await runD70BrowserSelftest(async (helpers) => {
		const base = "http://127.0.0.1:4173";
		const sourceHash = "#/changes?limit=100&order=change_id_asc";
		const targetHash = "#/timeline?limit=100&order=desc";
		const cases = [
			["instrumented read", {}, "present", true],
			["product profile without route-event ownership", { profile: true }, "present", false],
			["harness profile without signal", { profile: true, noSignal: true }, "token-missing", false],
			["harness read without signal", { noSignal: true }, "token-missing", false],
			["fetch before instrumentation", { bridgeLate: true }, "token-missing", false],
			["request before lifecycle activation", { activateLate: true }, "request-missing", false],
			["failure before lifecycle activation", { preamble: true }, "lifecycle-inactive", false],
			["request event absent", { unrecorded: true }, "request-missing", false],
			["malformed token", { malformed: true }, "token-invalid", false],
			["headers unavailable", { headersUnavailable: true }, "headers-unavailable", false],
			["late terminal after response", { responseFirst: true }, "present", false],
			["retired document", { reload: true }, "present", false],
			["lookup unavailable", { noLookup: true }, "present", false],
			["outside route dispatch", { outsideDispatch: true }, "present", false],
			["subframe", { subframe: true }, "present", false],
			["other origin", { otherOrigin: true }, "token-missing", false],
		];
		for (const [name, options, status, admitted] of cases) await t.test(name, async () => {
			const page = new FakePage(`${base}/${sourceHash}&token=route-secret`);
			const timers = new ManualTimers(); const failures = []; const listeners = [];
			const owner = helpers.createProfileRequestLifecycleActivationOwner({
				page, primaryBaseUrl: base, now: () => timers.now,
				setTimer: timers.setTimeout, clearTimer: timers.clearTimeout,
				onRequestFailure: (failure) => failures.push(failure),
			});
			if (!options.activateLate && !options.preamble) owner.start();
			let request, rejectFetch;
			const scope = {
				URL, Headers, Request, AbortSignal, crypto: { randomUUID: () => "00000000-0000-4000-8000-000000000001" },
				location: { href: page.url() }, setTimeout: timers.setTimeout,
				addEventListener: (_name, listener) => listeners.push(listener),
				fetch: (input, init) => {
					request = new FakeRequest({ url: input, frame: options.subframe ? {} : page.mainFrame() });
					request.headers = () => {
						if (options.headersUnavailable) throw Error("unavailable");
						return Object.fromEntries(new Headers(init?.headers));
					};
					if (!options.unrecorded) page.emit("request", request);
					return new Promise((_resolve, reject) => { rejectFetch = reject; });
				},
			};
			const install = () => helpers.installClientAbortProvenanceBridge(scope, { primaryBaseUrl: base });
			if (!options.bridgeLate) install();
			page.evaluate = async (_callback, token) => options.noLookup ? null : scope.__pointbreakClientAbortProvenance.take(token);
			const controller = new AbortController();
			const pending = scope.fetch(`${options.otherOrigin ? "http://other.test" : base}${options.profile ? "/api/v2/profile" : "/api/v2/history?limit=100&order=desc"}`, {
				...(options.noSignal ? {} : { signal: controller.signal }),
				headers: { Authorization: "Bearer header-secret", ...(options.malformed ? { "x-pointbreak-browser-provenance": "bad" } : {}) },
			});
			if (options.bridgeLate) install();
			if (options.activateLate) owner.start();
			if (options.responseFirst) page.emit("response", new FakeResponse(request));
			if (options.reload) page.emit("request", new FakeRequest({ frame: page.mainFrame(), navigation: true, resourceType: "document" }));
			page.setUrl(`${base}/${targetHash}&token=terminal-secret`); scope.location.href = page.url();
			page.emit("framenavigated", page.mainFrame());
			if (options.reload) page.emit("domcontentloaded");
			const event = { currentTarget: scope, eventPhase: 2 };
			listeners[0](event);
			if (options.outsideDispatch) { event.currentTarget = null; event.eventPhase = 0; }
			controller.abort("superseded"); event.currentTarget = null; event.eventPhase = 0;
			rejectFetch(Error("aborted")); await pending.catch(() => {});
			timers.advanceTo(12); page.emit("requestfailed", request);
			if (owner.isActive()) await owner.active().settleClientFailureInspections();
			const health = helpers.createRequestHealthSnapshot({ requestFailures: failures,
				isAdmissibleRequestFailure: () => false,
				isAdmissibleClientFailure: (failure) => owner.isActive() && helpers.isAdmissibleClientSupersessionFailure(failure, owner.active(), base),
			});
			assert.equal(health.unexpectedRequestFailures.length, admitted ? 0 : 1, JSON.stringify(health.clientSupersessionFailureEvidence));
			const evidence = admitted ? health.clientSupersessionFailureEvidence[0] : health.unexpectedRequestFailureEvidence[0];
			assert.equal(evidence.attribution.clientRecordStatus, status);
			assert.equal(evidence.attribution.requestOrdinal, ["request-missing", "lifecycle-inactive"].includes(status) ? null : 0);
			assert.equal(evidence.attribution.terminalHash, targetHash);
			assert.equal(evidence.attribution.originCategory, ["request-missing", "lifecycle-inactive"].includes(status) ? "unknown" : options.otherOrigin ? "other-origin" : "primary-origin");
			assert.equal(evidence.attribution.callerCategory, "unattributed", "a fetch marker is not proof of product versus harness authorship");
			assert.equal(evidence.attribution.initiator, ["request-missing", "lifecycle-inactive"].includes(status) ? "unavailable" : options.subframe ? "subframe" : "main-frame");
			assert.equal(evidence.attribution.lifecyclePhase, options.preamble ? "preamble" : "active");
			if (options.reload) {
				assert.equal(evidence.attribution.retired, true);
				assert.equal(evidence.attribution.documentGeneration, 0);
				assert.equal(evidence.attribution.terminalDocumentGeneration, 1);
			}
			if (options.responseFirst) assert.equal(evidence.attribution.requestState, "terminal");
			if (options.noLookup) assert.equal(evidence.clientSupersession.lookupStatus, "unavailable");
			page.setUrl(`${base}/#/later`);
			assert.equal(evidence.attribution.terminalHash, targetHash, "failure-time context stays frozen");
			const serialized = JSON.stringify(evidence);
			for (const secret of ["route-secret", "terminal-secret", "header-secret", "00000000-0000-4000-8000-000000000001", "Authorization"]) assert.equal(serialized.includes(secret), false);
		});
		const bound = createBoundProfileTransition(helpers);
		bound.page.emit("requestfailed", bound.request);
		assert.equal(bound.requestFailures[0].transition, bound.arm.transition, "existing profile proof stays bound to the exact Request");
		assert.equal(bound.requestFailures[0].attribution.routeVisitId, bound.arm.transition.requestRecord.routeVisitId);
		bound.page.setUrl(`${base}/#/changes?q=${"x".repeat(800)}&token=long-secret`);
		bound.page.emit("requestfailed", new FakeRequest());
		assert.equal(bound.requestFailures[1].attribution.terminalHash.length, 512);
		assert.equal(JSON.stringify(bound.requestFailures[1].attribution).includes("long-secret"), false);
	});
});

test("D71 production lifecycle defaults execute in the Playwright sparse VM", async () => {
	const page = new FakePage(
		"http://127.0.0.1:4173/#/changes?limit=100&order=change_id_asc",
	);
	const source = await renderBrowserProgram(`({
		mode: "full",
		server: {baseUrl: "http://127.0.0.1:4173"},
		__pointbreakD70Selftest: async ({createProfileRequestLifecycle}) => {
			const pageErrors = [];
			page.on("pageerror", (error) => pageErrors.push(error.message));
			const lifecycle = createProfileRequestLifecycle({
				page,
				primaryBaseUrl: "http://127.0.0.1:4173",
			});
			const bindTransition = () => {
				const visit = lifecycle.createRouteVisitIntent(
					"#/changes?limit=100&order=change_id_asc",
				);
				lifecycle.activateRouteVisit(visit);
				const request = {
					failure: () => null,
					frame: () => page.mainFrame(),
					isNavigationRequest: () => false,
					method: () => "GET",
					redirectedFrom: () => null,
					resourceType: () => "fetch",
					url: () => "http://127.0.0.1:4173/api/v2/profile",
				};
				page.emit("request", request);
				const certified = lifecycle.certifyChangesVisit(
					visit,
					visit.intendedHash,
				);
				const arm = lifecycle.snapshotProfileArm({
					arm: "optional",
					targetHash: "#/timeline?limit=100&order=desc",
				});
				arm.transition.destinationSucceeded = true;
				return {arm, certified, request};
			};

			const response = bindTransition();
			const responseSettlement = lifecycle.enterSettlementJoin(
				response.arm.transition,
			);
			page.emit("response", {request: () => response.request});
			const responseOutcome = (await responseSettlement).outcome;
			await Promise.resolve();
			const responseHistory = response.arm.transition.terminalHistory.length;

			const timeout = bindTransition();
			const timeoutSettlement = lifecycle.enterSettlementJoin(
				timeout.arm.transition,
			);
			page.rejectTimerWait();
			const timeoutOutcome = (await timeoutSettlement).outcome;

			page.waitForTimeoutMode = "reject";
			const rejected = bindTransition();
			const rejectedOutcome = (
				await lifecycle.enterSettlementJoin(rejected.arm.transition)
			).outcome;

			page.waitForTimeoutMode = "throw";
			const threw = bindTransition();
			const threwOutcome = (
				await lifecycle.enterSettlementJoin(threw.arm.transition)
			).outcome;
			return {
				certified: response.certified,
				pageErrors,
				pendingTimerWaits: page.pendingTimerWaits(),
				rejectedHistory: rejected.arm.transition.terminalHistory.length,
				rejectedTimer: rejected.arm.transition.timer,
				rejectedOutcome,
				responseHistory,
				responseOutcome,
				responseTimer: response.arm.transition.timer,
				timerDelayMs: page.lastWaitForTimeout,
				timeoutHistory: timeout.arm.transition.terminalHistory.length,
				timeoutOutcome,
				timeoutTimer: timeout.arm.transition.timer,
				threwHistory: threw.arm.transition.terminalHistory.length,
				threwOutcome,
				threwTimer: threw.arm.transition.timer,
			};
		},
	})`);
	const globals = runInNewContext(
		"({date: typeof Date, performance: typeof performance, setTimeout: typeof setTimeout, clearTimeout: typeof clearTimeout})",
		{},
	);
	assert.equal(globals.date, "function");
	assert.equal(globals.performance, "undefined");
	assert.equal(globals.setTimeout, "undefined");
	assert.equal(globals.clearTimeout, "undefined");
	const result = await runInNewContext(`(${source}\n)`, {
		page,
		__end__: () => {},
	});
	assert.equal(result.certified, true);
	assert.equal(result.pendingTimerWaits, 0);
	assert.deepEqual(Array.from(result.pageErrors), [
		"fake Page timer rejected",
		"fake Page timer threw",
	]);
	assert.equal(result.responseOutcome, "response");
	assert.equal(result.responseHistory, 1);
	assert.equal(result.responseTimer, null);
	assert.equal(result.timerDelayMs, 30_000);
	assert.equal(result.timeoutOutcome, "timeout");
	assert.equal(result.timeoutHistory, 1);
	assert.equal(result.timeoutTimer, null);
	assert.equal(result.rejectedOutcome, "timeout");
	assert.equal(result.rejectedHistory, 1);
	assert.equal(result.rejectedTimer, null);
	assert.equal(result.threwOutcome, "timeout");
	assert.equal(result.threwHistory, 1);
	assert.equal(result.threwTimer, null);
});

test("D72 lifecycle activation excludes capability setup and gates every focused result", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const classifierStart = source.indexOf(
		"function isAdmissibleProfileSupersessionFailure(",
	);
	assert.notEqual(
		classifierStart,
		-1,
		"missing exact D69 profile-supersession classifier",
	);
	const classifierEnd = source.indexOf("\n\tconst ", classifierStart);
	assert.ok(classifierEnd > classifierStart);
	const classify = new Function(
		`${source.slice(classifierStart, classifierEnd)}\nreturn isAdmissibleProfileSupersessionFailure;`,
	)();
	const result = await runD70BrowserSelftest(
		async ({
			createDiagnostics,
			createProfileRequestLifecycleActivationOwner,
			createRequestHealthSnapshot,
			recordFocusedRequestHealth,
		}) => {
			assert.equal(
				typeof createProfileRequestLifecycleActivationOwner,
				"function",
				"the production hook must expose the single-start activation owner",
			);
			assert.equal(
				typeof createRequestHealthSnapshot,
				"function",
				"the production hook must expose the shared D69 request-health snapshot",
			);
			assert.equal(
				typeof recordFocusedRequestHealth,
				"function",
				"the production hook must expose the focused lifecycle/request-health assertion",
			);

			const primaryBaseUrl = "http://127.0.0.1:4173";
			const snapshotRequestHealth = (requestFailures) =>
				createRequestHealthSnapshot({
					requestFailures,
					isAdmissibleRequestFailure: (failure) =>
						classify(failure, primaryBaseUrl),
				});
			const buildOwner = (
				url = `${primaryBaseUrl}/#/?token=bootstrap-secret`,
			) => {
				const page = new FakePage(url);
				const lifecycleFailures = [];
				const requestFailures = [];
				const timers = new ManualTimers();
				const owner = createProfileRequestLifecycleActivationOwner({
					page,
					primaryBaseUrl,
					now: () => timers.now,
					setTimer: timers.setTimeout,
					clearTimer: timers.clearTimeout,
					onLifecycleFailure: (failure) =>
						lifecycleFailures.push(failure),
					onRequestFailure: (failure) => requestFailures.push(failure),
				});
				return { lifecycleFailures, owner, page, requestFailures };
			};
			const lifecycleEvents = [
				"request",
				"response",
				"requestfinished",
				"requestfailed",
				"framenavigated",
				"domcontentloaded",
			];
			const assertDormantListeners = (page) => {
				for (const event of lifecycleEvents) {
					assert.equal(
						page.listenerCount(event),
						event === "requestfailed" ? 1 : 0,
						`${event} listener count before activation`,
					);
				}
			};
			const assertActiveListeners = (page) => {
				for (const event of lifecycleEvents) {
					assert.equal(
						page.listenerCount(event),
						1,
						`${event} listener count after activation`,
					);
				}
			};

			const preamble = buildOwner();
			assertDormantListeners(preamble.page);
			assert.throws(
				() => preamble.owner.active(),
				/not active|before start/i,
			);
			const preambleRequests = [];
			for (const [index, origin] of [
				primaryBaseUrl,
				"http://127.0.0.1:4174",
				"http://127.0.0.1:4175",
				"http://127.0.0.1:4176",
			].entries()) {
				preamble.page.setUrl(`${origin}/#/?token=capability-${index}`);
				const first = new FakeRequest({
					frame: preamble.page.mainFrame(),
					navigation: true,
					resourceType: "document",
					url: `${origin}/`,
				});
				const second = new FakeRequest({
					frame: preamble.page.mainFrame(),
					navigation: true,
					redirectedFrom: null,
					resourceType: "document",
					url: `${origin}/`,
				});
				preambleRequests.push(first, second);
				preamble.page.emit("request", first);
				preamble.page.emit("request", second);
				preamble.page.emit("domcontentloaded");
			}
			const mismatch = new FakeRequest({
				frame: preamble.page.mainFrame(),
				navigation: true,
				resourceType: "document",
				url: `${primaryBaseUrl}/`,
			});
			preambleRequests.push(mismatch);
			preamble.page.emit("request", mismatch);
			preamble.page.emit("domcontentloaded");
			assertDormantListeners(preamble.page);
			assert.deepEqual(preamble.lifecycleFailures, []);
			assert.deepEqual(preamble.requestFailures, []);

			const activeLifecycle = preamble.owner.start();
			assert.notEqual(typeof activeLifecycle?.then, "function");
			assert.equal(preamble.owner.active(), activeLifecycle);
			assertActiveListeners(preamble.page);
			assert.equal(
				activeLifecycle.state().committedDocumentGeneration,
				0,
			);
			for (const request of preambleRequests) {
				assert.equal(activeLifecycle.requestRecord(request), null);
			}
			assert.throws(() => preamble.owner.start(), /already active|start.*once/i);

			const committedRoot = new FakeRequest({
				frame: preamble.page.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			preamble.page.emit("request", committedRoot);
			preamble.page.emit("domcontentloaded");
			assert.equal(
				activeLifecycle.state().committedDocumentGeneration,
				1,
			);
			const overlapFirst = new FakeRequest({
				frame: preamble.page.mainFrame(),
				navigation: true,
				redirectedFrom: null,
				resourceType: "document",
			});
			const overlapSecond = new FakeRequest({
				frame: preamble.page.mainFrame(),
				navigation: true,
				redirectedFrom: null,
				resourceType: "document",
			});
			preamble.page.emit("request", overlapFirst);
			preamble.page.emit("request", overlapSecond);
			preamble.page.emit("domcontentloaded");
			assert.equal(
				activeLifecycle.state().committedDocumentGeneration,
				1,
				"an active independent-root A/B/DCL sequence must not commit",
			);
			assert.equal(activeLifecycle.state().pendingNavigationRoot, null);
			assert.equal(preamble.lifecycleFailures.length, 1);
			assert.match(
				preamble.lifecycleFailures[0].detail,
				/overlap|unrelated/i,
			);

			const preambleFailure = buildOwner();
			const failedBeforeStart = new FakeRequest({
				failure: "net::ERR_FAILED",
				frame: preambleFailure.page.mainFrame(),
				navigation: true,
				resourceType: "document",
				url: `${primaryBaseUrl}/bootstrap?token=raw-capability&keep=1#/?token=fragment-capability`,
			});
			preambleFailure.page.emit("requestfailed", failedBeforeStart);
			assert.equal(preambleFailure.requestFailures.length, 1);
			assert.equal(preambleFailure.requestFailures[0].transition, null);
			assert.equal(preambleFailure.requestFailures[0].url, "/bootstrap?keep=1");
			assert.equal(
				JSON.stringify(preambleFailure.requestFailures[0]).includes("capability"),
				false,
			);
			const failedBeforeStartHealth = snapshotRequestHealth(
				preambleFailure.requestFailures,
			);
			assert.equal(failedBeforeStartHealth.unexpectedRequestFailures.length, 1);
			const preambleDiagnostics = createDiagnostics();
			recordFocusedRequestHealth({
				diagnostics: preambleDiagnostics,
				requestLifecycleFailures: [],
				requestHealth: failedBeforeStartHealth,
			});
			const preambleReport = preambleDiagnostics.result({ screenshotCount: 0 });
			assert.equal(preambleReport.assertionCount, 1);
			assert.equal(preambleReport.sectionCount, 0);
			assert.equal(preambleReport.status, "failed");
			assert.equal(preambleReport.failures[0].section, "Unsectioned");

			const handoff = buildOwner();
			const failedAfterStart = new FakeRequest({
				failure: "net::ERR_FAILED",
				frame: handoff.page.mainFrame(),
				url: `${primaryBaseUrl}/bootstrap?token=raw-capability&keep=1#/?token=fragment-capability`,
			});
			handoff.page.emit("request", failedAfterStart);
			const handoffLifecycle = handoff.owner.start();
			assertActiveListeners(handoff.page);
			handoff.page.emit("requestfailed", failedAfterStart);
			assert.equal(handoff.requestFailures.length, 1);
			assert.equal(handoff.requestFailures[0].transition, null);
			assert.equal(handoff.requestFailures[0].retired, false);
			assert.equal(handoff.requestFailures[0].url, "/bootstrap?keep=1");
			assert.equal(
				JSON.stringify(handoff.requestFailures[0]).includes("capability"),
				false,
			);
			assert.equal(handoffLifecycle.requestRecord(failedAfterStart), null);
			const handoffHealth = snapshotRequestHealth(handoff.requestFailures);
			assert.equal(handoffHealth.unexpectedRequestFailures.length, 1);

			const unarmedRequest = new FakeRequest({
				failure: "net::ERR_FAILED",
				frame: handoff.page.mainFrame(),
			});
			handoff.page.emit("request", unarmedRequest);
			handoff.page.emit("requestfailed", unarmedRequest);
			assert.equal(handoff.requestFailures.at(-1).transition, null);
			const unarmedHealth = snapshotRequestHealth([
				handoff.requestFailures.at(-1),
			]);
			assert.equal(unarmedHealth.unexpectedRequestFailures.length, 1);

			const retired = buildOwner(
				`${primaryBaseUrl}/#/changes?limit=100&order=change_id_asc`,
			);
			const retiredLifecycle = retired.owner.start();
			const retiredRequest = new FakeRequest({
				frame: retired.page.mainFrame(),
			});
			retired.page.emit("request", retiredRequest);
			const replacement = new FakeRequest({
				frame: retired.page.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			retired.page.emit("request", replacement);
			retired.page.emit("domcontentloaded");
			assert.equal(retiredLifecycle.requestRecord(retiredRequest).retired, true);
			retired.page.emit("requestfailed", retiredRequest);
			assert.equal(retired.requestFailures.length, 1);
			assert.equal(retired.requestFailures[0].retired, true);
			const retiredHealth = snapshotRequestHealth(retired.requestFailures);
			assert.equal(retiredHealth.unexpectedRequestFailures.length, 1);

			const admissibleFailure = () => {
				const request = {};
				return {
					request,
					transition: {
						arm: "required",
						sourceHash: "#/changes?limit=100&order=change_id_asc",
						targetHash: "#/timeline?limit=100&order=desc",
						profileRequestsBeforeNavigation: [request],
						destinationSucceeded: true,
					},
					method: "GET",
					resourceType: "fetch",
					url: `${primaryBaseUrl}/api/v2/profile`,
					error: "net::ERR_ABORTED",
					retired: false,
				};
			};
			const exactHealth = snapshotRequestHealth([admissibleFailure()]);
			assert.equal(exactHealth.profileSupersessionAdmissionWithinBound, true);
			assert.equal(exactHealth.unexpectedRequestFailures.length, 0);
			const exactDiagnostics = createDiagnostics();
			recordFocusedRequestHealth({
				diagnostics: exactDiagnostics,
				requestLifecycleFailures: [],
				requestHealth: exactHealth,
			});
			const exactReport = exactDiagnostics.result({ screenshotCount: 0 });
			assert.equal(exactReport.assertionCount, 1);
			assert.equal(exactReport.sectionCount, 0);
			assert.equal(exactReport.status, "passed");

			const multipleHealth = snapshotRequestHealth([
				admissibleFailure(),
				admissibleFailure(),
			]);
			assert.equal(multipleHealth.profileSupersessionAdmissionWithinBound, false);
			assert.equal(multipleHealth.unexpectedRequestFailures.length, 2);
			const lifecycleDiagnostics = createDiagnostics();
			recordFocusedRequestHealth({
				diagnostics: lifecycleDiagnostics,
				requestLifecycleFailures: preamble.lifecycleFailures,
				requestHealth: exactHealth,
			});
			const lifecycleReport = lifecycleDiagnostics.result({ screenshotCount: 0 });
			assert.equal(lifecycleReport.assertionCount, 1);
			assert.equal(lifecycleReport.sectionCount, 0);
			assert.equal(lifecycleReport.status, "failed");
			return true;
		},
	);
	assert.equal(result, true);

	const ownerConstruction = source.indexOf(
		"const requestLifecycleOwner = createProfileRequestLifecycleActivationOwner(",
	);
	const primaryBootstrap = source.indexOf(
		"await page.goto(bootstrapUrl(config.server)",
	);
	const startCalls = [...source.matchAll(/requestLifecycleOwner\.start\(\);/g)].map(
		(match) => match.index,
	);
	assert.ok(ownerConstruction >= 0 && ownerConstruction < primaryBootstrap);
	assert.equal(startCalls.length, 2);
	assert.ok(startCalls[0] > primaryBootstrap);
	for (const mode of [
		"shakedown-timeline-boundary",
		"shakedown-exact-history-focus",
		"shakedown-return-destinations",
		"shakedown",
	]) {
		const branch = source.indexOf(`if (config.mode === "${mode}")`);
		assert.ok(
			branch > startCalls[0],
			`${mode} must activate after bootstrap and before its first open`,
		);
	}
	const openStart = source.indexOf("const open = async (");
	const activeAccess = source.indexOf(
		"const requestLifecycle = requestLifecycleOwner.active();",
		openStart,
	);
	assert.ok(
		startCalls[1] > openStart && startCalls[1] < activeAccess,
		"full activation must occur inside open before lifecycle access",
	);
	const firstLifecycleOperation = source.indexOf(
		"requestLifecycle.createRouteVisitIntent(targetHash)",
		openStart,
	);
	assert.ok(activeAccess > openStart && activeAccess < firstLifecycleOperation);
	const readerReadiness = source.indexOf(
		'await diagnostics.section("Reader readiness"',
	);
	const finalPreambleNavigation = source.indexOf(
		'await page.goto(url(""), { waitUntil: "domcontentloaded" })',
		readerReadiness,
	);
	const firstFullSection = source.indexOf(
		'await diagnostics.section("Timeline overview and chronology"',
		readerReadiness,
	);
	const firstFullOpen = source.indexOf(
		'setup: () => open("", layouts[0], "default Timeline startup")',
		firstFullSection,
	);
	assert.ok(
		finalPreambleNavigation > readerReadiness &&
			firstFullSection > finalPreambleNavigation &&
			firstFullOpen > firstFullSection,
		"the first full open must execute only after final Reader readiness",
	);
	assert.equal(
		(source.match(/recordCurrentFocusedRequestHealth\(\);/g) ?? []).length,
		4,
		"every focused result must record the shared request-health assertion",
	);
	assert.equal(
		(
			source.match(
				/recordCurrentFocusedRequestHealth\(\);\n\t\tconst focusedShakedownResult = diagnostics\.result/g,
			) ?? []
		).length,
		3,
	);
	assert.equal(
		(
			source
				.replace(
					/\n\s*\/\/ POINTBREAK_D78_BASE_PROOF_BEGIN[\s\S]*?\n\s*\/\/ POINTBREAK_D78_BASE_PROOF_END/,
					"",
				)
				.match(
					/recordCurrentFocusedRequestHealth\(\);\n\t\tconst shakedownResult = diagnostics\.result/g,
				) ?? []
		).length,
		1,
	);
	const focusedHealthStart = source.indexOf(
		"function recordFocusedRequestHealth(",
	);
	const focusedHealthEnd = source.indexOf("\n\tfunction ", focusedHealthStart + 1);
	assert.ok(focusedHealthStart >= 0 && focusedHealthEnd > focusedHealthStart);
	assert.equal(
		(
			source
				.slice(focusedHealthStart, focusedHealthEnd)
				.match(/diagnostics\.expect\(/g) ?? []
		).length,
		1,
		"the shared focused gate must add exactly one diagnostic assertion",
	);
	const readerSectionEnd = source.indexOf(
		'\n\tawait diagnostics.section("Timeline overview and chronology"',
		readerReadiness,
	);
	assert.ok(readerSectionEnd > readerReadiness);
	assert.doesNotMatch(
		source.slice(readerReadiness, readerSectionEnd),
		/requestLifecycleOwner\.start\(\);/,
		"the frozen Reader section slice must not absorb activation",
	);
	const healthSnapshots = [
		...source.matchAll(/createRequestHealthSnapshot\(\{/g),
	].map((match) => match.index);
	assert.equal(healthSnapshots.length, 2);
	assert.equal(
		(source.match(/requestHealthSnapshot\(\)/g) ?? []).length,
		2,
		"focused and full completion must share one runtime health snapshot closure",
	);
	const browserRuntime = source.indexOf(
		'await diagnostics.section("Browser runtime"',
	);
	assert.ok(healthSnapshots[1] < browserRuntime);
});

test("D73 diagnostics distinguish bounded exact-detail reload event sequences", async () => {
	const result = await runD70BrowserSelftest(
		async ({ createDiagnostics, createProfileRequestLifecycle }) => {
			const primaryBaseUrl = "http://127.0.0.1:4173";
			const intendedHash =
				"#/changes/change%3Asha256%3Aaa/revisions/rev%3Asha256%3Abb?artifactHash=sha256%3Acc&limit=100&order=change_id_asc";
			const runSequence = (hashes) => {
				const page = new FakePage(
					`${primaryBaseUrl}/#/?token=bootstrap-secret`,
				);
				const lifecycleFailures = [];
				const lifecycle = createProfileRequestLifecycle({
					page,
					primaryBaseUrl,
					onLifecycleFailure: (failure) =>
						lifecycleFailures.push(failure),
				});
				assert.equal(
					typeof lifecycle.routeVisitDiagnostic,
					"function",
					"the production lifecycle must expose one bounded safe diagnostic snapshot",
				);
				const visit = lifecycle.createRouteVisitIntent(intendedHash);
				lifecycle.activateRouteVisit(visit, { navigationKind: "reload" });
				const root = new FakeRequest({
					frame: page.mainFrame(),
					navigation: true,
					resourceType: "document",
					url: `${primaryBaseUrl}/?token=raw-capability`,
				});
				page.emit("request", root);
				for (const hash of hashes) {
					page.setUrl(`${primaryBaseUrl}/${hash}`);
					page.emit("framenavigated", page.mainFrame());
				}
				page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
				page.emit("domcontentloaded");
				const certified = lifecycle.certifyChangesVisit(visit, intendedHash);
				return {
					certified,
					lifecycleFailures,
					trace: lifecycle.routeVisitDiagnostic(visit),
				};
			};

			const duplicate = runSequence([intendedHash, intendedHash]);
			assert.equal(duplicate.certified, false);
			assert.deepEqual(duplicate.lifecycleFailures, []);
			assert.equal(
				duplicate.trace.schema,
				"pointbreak.browser-route-visit-diagnostic",
			);
			assert.equal(duplicate.trace.version, 1);
			assert.equal(duplicate.trace.navigationKind, "reload");
			assert.equal(duplicate.trace.activationGeneration, 0);
			assert.equal(duplicate.trace.committedGeneration, 1);
			assert.equal(duplicate.trace.frameEntryCount, 2);
			assert.equal(duplicate.trace.frameEntries.length, 2);
			assert.equal(duplicate.trace.overflowed, false);
			assert.deepEqual(
				duplicate.trace.frameEntries.map((entry) => entry.targetMatch),
				[true, true],
			);
			assert.equal(duplicate.trace.frameEntries[0].ownedVisitIdBefore, 1);
			assert.equal(duplicate.trace.frameEntries[0].ownedVisitIdAfter, null);
			assert.equal(duplicate.trace.frameEntries[0].routeObservedAfter, true);
			assert.equal(duplicate.trace.frameEntries[1].visitStateAfter, "retired");
			assert.deepEqual(duplicate.trace.root, {
				ambiguous: false,
				bound: true,
				commitCount: 1,
				committed: true,
				ordinal: 1,
				present: true,
				same: true,
			});
			assert.deepEqual(duplicate.trace.certification.predicates, {
				actionOwned: true,
				changesHash: true,
				pageMatchesSemantic: true,
				pendingState: false,
				routeObserved: true,
				sameVisit: false,
				semanticMatchesIntended: true,
			});
			assert.equal(duplicate.trace.certification.reloadChain.rootBound, true);
			assert.equal(duplicate.trace.certification.reloadChain.rootSame, true);
			assert.equal(
				duplicate.trace.certification.reloadChain.rootUnambiguous,
				true,
			);
			assert.equal(duplicate.trace.certification.reloadChain.commitCount, 1);

			const transient = runSequence([
				intendedHash,
				"#/timeline?limit=100&order=desc",
			]);
			assert.equal(transient.certified, false);
			assert.deepEqual(
				transient.trace.frameEntries.map((entry) => entry.targetMatch),
				[true, false],
				"the diagnostic must distinguish target duplicates from a transient mismatch",
			);
			assert.equal(transient.trace.certification.predicates.sameVisit, false);

			const overflow = runSequence([
				intendedHash,
				intendedHash,
				intendedHash,
				intendedHash,
				intendedHash,
			]);
			assert.equal(overflow.trace.frameEntryCount, 5);
			assert.equal(overflow.trace.frameEntries.length, 4);
			assert.equal(overflow.trace.overflowed, true);

			for (const trace of [duplicate.trace, transient.trace, overflow.trace]) {
				const serialized = JSON.stringify(trace);
				assert.doesNotMatch(
					serialized,
					/bootstrap-secret|raw-capability|authorization|bearer|actor:|store path|store content|response body|requestUrl/i,
				);
				assert.doesNotMatch(serialized, /http:\/\//);
			}

			const diagnostics = createDiagnostics();
			await diagnostics.section("D73 rejected reload visit", async () => {
				diagnostics.requireCondition(
					false,
					"D73 route visit",
					"the semantic Changes destination could not certify its route visit",
					{
						expected: { hash: intendedHash },
						actual: { hash: intendedHash, routeVisitTrace: duplicate.trace },
					},
				);
			});
			const report = diagnostics.result({ screenshotCount: 0 });
			assert.equal(report.status, "failed");
			assert.equal(report.failures.length, 1);
			assert.equal(
				report.failures[0].actual.routeVisitTrace.schema,
				"pointbreak.browser-route-visit-diagnostic",
			);
			assert.doesNotMatch(
				JSON.stringify(report),
				/bootstrap-secret|raw-capability|authorization|bearer|actor:|store path|store content|response body|requestUrl|http:\/\//i,
			);

			const passingPage = new FakePage(`${primaryBaseUrl}/${intendedHash}`);
			const passingLifecycle = createProfileRequestLifecycle({
				page: passingPage,
				primaryBaseUrl,
			});
			const passingVisit =
				passingLifecycle.createRouteVisitIntent(intendedHash);
			passingLifecycle.activateRouteVisit(passingVisit, {
				navigationKind: "goto",
			});
			assert.equal(
				passingLifecycle.certifyChangesVisit(passingVisit, intendedHash),
				true,
			);
			assert.equal(
				passingLifecycle.routeVisitDiagnostic(passingVisit),
				null,
				"an ordinary passing certification must not publish a failure trace",
			);
			return true;
		},
	);
	assert.equal(result, true);

	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const certificationCall = source.indexOf(
		"requestLifecycle.certifyChangesVisit(targetVisit, semanticHash)",
	);
	assert.notEqual(certificationCall, -1);
	const certificationFailure = source.slice(
		certificationCall,
		source.indexOf("\n\t\t}", certificationCall),
	);
	assert.match(
		certificationFailure,
		/routeVisitTrace:\s*requestLifecycle\.routeVisitDiagnostic\(targetVisit\)/,
		"the exact certification failure must carry only the bounded safe lifecycle snapshot",
	);
});

test("D74 Changes-lens classification is segment-bounded for exact routes", async () => {
	const result = await runD70BrowserSelftest(
		async ({ createProfileRequestLifecycle }) => {
			const primaryBaseUrl = "http://127.0.0.1:4173";
			const change = "change%3Asha256%3Aaa";
			const revision = "rev%3Asha256%3Abb";
			const artifactQuery = "artifactHash=sha256%3Acc";
			const runCase = ({ intendedHash, pageHash = intendedHash }) => {
				const renderedHash = typeof pageHash === "string" ? pageHash : "#/";
				const page = new FakePage(`${primaryBaseUrl}/${renderedHash}`);
				const lifecycle = createProfileRequestLifecycle({
					page,
					primaryBaseUrl,
				});
				const visit = lifecycle.createRouteVisitIntent(intendedHash);
				lifecycle.activateRouteVisit(visit);
				const request = new FakeRequest({ frame: page.mainFrame() });
				page.emit("request", request);
				return {
					attributed:
						lifecycle.requestRecord(request)?.routeVisitId === visit.id,
					certified: lifecycle.certifyChangesVisit(
						visit,
						visit.intendedHash,
					),
				};
			};

			const positives = [
				"#/changes",
				"#/changes?limit=100&order=change_id_asc",
				`#/changes/${change}?limit=100&order=change_id_asc`,
				`#/changes/${change}/revisions/${revision}?${artifactQuery}`,
				`#/changes/${change}/revisions/${revision}/resource?${artifactQuery}`,
			];
			assert.deepEqual(
				positives.map((intendedHash) => ({
					intendedHash,
					...runCase({ intendedHash }),
				})),
				positives.map((intendedHash) => ({
					intendedHash,
					attributed: true,
					certified: true,
				})),
				"list, Change, Revision, and resource routes must share one Changes-lens boundary",
			);

			const negatives = [
				null,
				"",
				"#/change",
				"#/changes/",
				"#/changes/?limit=100",
				"#/changeset",
				"#/changes-extra",
				`#/changes%2F${change}`,
				"#/timeline",
				"#/attention",
				"#changes",
				"/changes",
			];
			assert.deepEqual(
				negatives.map((intendedHash) => runCase({ intendedHash })),
				negatives.map(() => ({ attributed: false, certified: false })),
				"empty, neighboring-prefix, encoded-separator, and other-lens hashes must remain ineligible",
			);

			const exactRevision =
				`#/changes/${change}/revisions/${revision}?${artifactQuery}`;
			assert.deepEqual(
				runCase({ intendedHash: exactRevision, pageHash: "#/timeline" }),
				{ attributed: false, certified: false },
				"lens membership must not replace exact source/page hash equality",
			);
			return true;
		},
	);
	assert.equal(result, true);
});

test("D75 diagnostics bind one exact goto action window and expose D77 negatives", async () => {
	const result = await runD70BrowserSelftest(
		async ({
			classifyRouteVisitAction,
			classifyRouteVisitActionResult,
			createProfileRequestLifecycle,
		}) => {
			assert.equal(
				typeof classifyRouteVisitAction,
				"function",
				"the production helper must own the closed D75 action class",
			);
			assert.equal(
				typeof classifyRouteVisitActionResult,
				"function",
				"the production helper must classify resolved results without retaining them",
			);
			const eligibleActionClass = "exact-detail-changes-goto";
			const ineligibleActionClass = "ineligible";
			assert.deepEqual(
				[
					{
						expectedLens: "changes",
						expectsExactReading: true,
						reload: false,
					},
					{
						expectedLens: "changes",
						expectsExactReading: false,
						reload: false,
					},
					{
						expectedLens: "changes",
						expectsExactReading: true,
						reload: true,
					},
					{
						expectedLens: "timeline",
						expectsExactReading: true,
						reload: false,
					},
					{
						expectedLens: "attention",
						expectsExactReading: true,
						reload: false,
					},
					{
						expectedLens: "history",
						expectsExactReading: true,
						reload: false,
					},
				].map(classifyRouteVisitAction),
				[
					eligibleActionClass,
					ineligibleActionClass,
					ineligibleActionClass,
					ineligibleActionClass,
					ineligibleActionClass,
					ineligibleActionClass,
				],
			);

			const primaryBaseUrl = "http://127.0.0.1:4173";
			const sourceHash =
				"#/changes?limit=100&order=change_id_asc&token=bootstrap-secret";
			const intendedHash =
				"#/changes/change%3Asha256%3Aaa/revisions/rev%3Asha256%3Abb?artifactHash=sha256%3Acc&limit=100&order=change_id_asc";
			assert.equal(
				classifyRouteVisitActionResult(null),
				"same-document-null",
			);
			assert.equal(
				classifyRouteVisitActionResult(
					new FakeResponse(new FakeRequest()),
				),
				"document-response",
			);
			const makeAction = ({
				actionClass = eligibleActionClass,
				frame = null,
				navigationKind = "goto",
				pageUrl = `${primaryBaseUrl}/${sourceHash}`,
			} = {}) => {
				const page = new FakePage(pageUrl);
				if (frame !== null) page.setMainFrame(frame);
				const lifecycle = createProfileRequestLifecycle({
					page,
					primaryBaseUrl,
				});
				const visit = lifecycle.createRouteVisitIntent(intendedHash);
				const actionToken = lifecycle.activateRouteVisit(visit, {
					actionClass,
					capturedMainFrame: page.mainFrame(),
					navigationKind,
					sourceHash: page.url(),
				});
				return { actionToken, lifecycle, page, visit };
			};
			const actionSummary = (action) => ({
				actionClass: action.actionClass,
				activationGeneration: action.activationGeneration,
				capturedMainFrame: action.capturedMainFrame,
				current: action.current,
				currentGeneration: action.currentGeneration,
				domContentLoadedCount: action.domContentLoadedCount,
				eligibility: action.eligibility,
				intendedHash: action.intendedHash,
				mainFrameNavigationRequestCount:
					action.mainFrameNavigationRequestCount,
				navigationRootCount: action.navigationRootCount,
				phase: action.phase,
				resultKind: action.resultKind,
				settlementGeneration: action.settlementGeneration,
				sourceHash: action.sourceHash,
			});

			const one = makeAction();
			assert.equal(typeof one.lifecycle.invokeRouteVisitAction, "function");
			assert.equal(typeof one.lifecycle.settleRouteVisitAction, "function");
			assert.equal(typeof one.lifecycle.routeVisitActionDiagnostic, "function");
			assert.deepEqual(
				actionSummary(one.lifecycle.routeVisitActionDiagnostic(one.visit)),
				{
					actionClass: eligibleActionClass,
					activationGeneration: 0,
					capturedMainFrame: true,
					current: true,
					currentGeneration: 0,
					domContentLoadedCount: 0,
					eligibility: "pending",
					intendedHash,
					mainFrameNavigationRequestCount: 0,
					navigationRootCount: 0,
					phase: "created",
					resultKind: "unsettled",
					settlementGeneration: null,
					sourceHash:
						"#/changes?limit=100&order=change_id_asc",
				},
			);
			assert.equal(
				one.lifecycle.invokeRouteVisitAction(one.visit, one.actionToken),
				true,
			);
			assert.equal(
				one.lifecycle.routeVisitActionDiagnostic(one.visit).phase,
				"invoked",
			);
			one.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
			one.page.emit("framenavigated", one.page.mainFrame());
			assert.deepEqual(
				one.lifecycle
					.routeVisitActionDiagnostic(one.visit)
					.frameEntries.map((entry) => ({
						actionCurrent: entry.actionCurrent,
						actionFrameHashAvailable: entry.actionFrameHashAvailable,
						actionPhase: entry.actionPhase,
						actionTargetMatch: entry.actionTargetMatch,
						capturedFrameMatch: entry.capturedFrameMatch,
					})),
				[
					{
						actionCurrent: true,
						actionFrameHashAvailable: true,
						actionPhase: "invoked",
						actionTargetMatch: true,
						capturedFrameMatch: true,
					},
				],
			);
			assert.equal(
				one.lifecycle.settleRouteVisitAction(
					one.visit,
					one.actionToken,
					classifyRouteVisitActionResult(null),
				),
				true,
			);
			assert.equal(
				one.lifecycle.routeVisitActionDiagnostic(one.visit).resultKind,
				"same-document-null",
			);
			assert.equal(
				one.lifecycle.routeVisitActionDiagnostic(one.visit).eligibility,
				"eligible",
			);
			assert.equal(
				one.lifecycle.certifyChangesVisit(one.visit, intendedHash),
				true,
				"Candidate 1 must preserve the accepted one-event result",
			);
			assert.equal(
				one.lifecycle.routeVisitActionDiagnostic(one.visit).phase,
				"certified",
			);
			assert.equal(one.lifecycle.routeVisitDiagnostic(one.visit), null);

			const preWindow = makeAction();
			preWindow.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
			preWindow.page.emit("framenavigated", preWindow.page.mainFrame());
			assert.equal(
				preWindow.lifecycle.routeVisitActionDiagnostic(preWindow.visit)
					.frameEntries[0].actionPhase,
				"created",
			);
			assert.equal(
				preWindow.lifecycle.invokeRouteVisitAction(
					preWindow.visit,
					preWindow.actionToken,
				),
				false,
			);
			assert.equal(
				preWindow.lifecycle.settleRouteVisitAction(
					preWindow.visit,
					preWindow.actionToken,
					"same-document-null",
				),
				false,
			);
			assert.equal(
				preWindow.lifecycle.certifyChangesVisit(preWindow.visit, intendedHash),
				false,
				"D77 makes an exact event before invocation permanently ineligible",
			);

			const postWindow = makeAction();
			assert.equal(
				postWindow.lifecycle.invokeRouteVisitAction(
					postWindow.visit,
					postWindow.actionToken,
				),
				true,
			);
			assert.equal(
				postWindow.lifecycle.settleRouteVisitAction(
					postWindow.visit,
					postWindow.actionToken,
					"same-document-null",
				),
				true,
			);
			postWindow.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
			postWindow.page.emit("framenavigated", postWindow.page.mainFrame());
			assert.equal(
				postWindow.lifecycle.routeVisitActionDiagnostic(postWindow.visit)
					.frameEntries[0].actionPhase,
				"settled",
			);
			assert.equal(
				postWindow.lifecycle.certifyChangesVisit(postWindow.visit, intendedHash),
				false,
				"D77 admits settled phase only after an invoked-phase event 1",
			);

			const stale = makeAction();
			assert.equal(
				stale.lifecycle.invokeRouteVisitAction(
					stale.visit,
					stale.actionToken,
				),
				true,
			);
			const replacement = stale.lifecycle.createRouteVisitIntent(intendedHash);
			const replacementToken = stale.lifecycle.activateRouteVisit(replacement, {
				actionClass: eligibleActionClass,
				capturedMainFrame: stale.page.mainFrame(),
				navigationKind: "goto",
				sourceHash: stale.page.url(),
			});
			assert.equal(
				stale.lifecycle.routeVisitActionDiagnostic(stale.visit).phase,
				"retired",
			);
			assert.equal(
				stale.lifecycle.routeVisitActionDiagnostic(stale.visit).current,
				false,
			);
			assert.equal(
				stale.lifecycle.routeVisitActionDiagnostic(replacement).current,
				true,
				"the replacement must own a distinct opaque current action",
			);
			assert.equal(
				stale.lifecycle.settleRouteVisitAction(
					stale.visit,
					stale.actionToken,
					"same-document-null",
				),
				false,
				"a stale completion must be ignored without touching the replacement action",
			);
			assert.equal(
				stale.lifecycle.routeVisitActionDiagnostic(stale.visit).resultKind,
				"same-document-null",
				"the retired action may retain its own safe result without mutating current ownership",
			);
			assert.equal(
				stale.lifecycle.routeVisitActionDiagnostic(stale.visit).phase,
				"retired",
				"a stale settlement must not revive or replace the current action",
			);
			assert.equal(
				stale.lifecycle.routeVisitActionDiagnostic(replacement).phase,
				"created",
			);
			assert.equal(
				stale.lifecycle.invokeRouteVisitAction(replacement, stale.actionToken),
				false,
				"a wrong opaque token must not invoke the current action",
			);
			assert.equal(
				stale.lifecycle.invokeRouteVisitAction(replacement, replacementToken),
				true,
			);

			const responseCase = makeAction();
			const responseRequest = new FakeRequest({
				frame: responseCase.page.mainFrame(),
			});
			const response = new FakeResponse(responseRequest);
			assert.equal(
				responseCase.lifecycle.invokeRouteVisitAction(
					responseCase.visit,
					responseCase.actionToken,
				),
				true,
			);
			assert.equal(
				responseCase.lifecycle.settleRouteVisitAction(
					responseCase.visit,
					responseCase.actionToken,
					classifyRouteVisitActionResult(response),
				),
				true,
			);
			assert.equal(
				responseCase.lifecycle.routeVisitActionDiagnostic(responseCase.visit)
					.resultKind,
				"document-response",
			);
			assert.equal(
				responseCase.lifecycle.routeVisitActionDiagnostic(responseCase.visit)
					.eligibility,
				"ineligible",
				"a document-response goto must not remain D75-eligible",
			);
			assert.equal(
				responseCase.lifecycle.settleRouteVisitAction(
					responseCase.visit,
					responseCase.actionToken,
					"same-document-null",
				),
				false,
				"an action result must settle exactly once",
			);
			assert.equal(
				responseCase.lifecycle.routeVisitActionDiagnostic(responseCase.visit)
					.resultKind,
				"document-response",
			);

			const thrown = makeAction();
			assert.equal(
				thrown.lifecycle.invokeRouteVisitAction(
					thrown.visit,
					thrown.actionToken,
				),
				true,
			);
			assert.equal(
				thrown.lifecycle.settleRouteVisitAction(
					thrown.visit,
					thrown.actionToken,
					"threw",
				),
				true,
			);
			assert.equal(
				thrown.lifecycle.routeVisitActionDiagnostic(thrown.visit).resultKind,
				"threw",
			);
			assert.equal(
				thrown.lifecycle.routeVisitActionDiagnostic(thrown.visit).eligibility,
				"ineligible",
			);

			const replacementFrame = new FakeFrame(
				() => `${primaryBaseUrl}/${intendedHash}`,
			);
			const wrongFrame = makeAction();
			wrongFrame.page.setMainFrame(replacementFrame);
			wrongFrame.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
			wrongFrame.page.emit("framenavigated", replacementFrame);
			assert.equal(
				wrongFrame.lifecycle.routeVisitActionDiagnostic(wrongFrame.visit)
					.frameEntries[0].capturedFrameMatch,
				false,
				"captured-frame identity must use object identity rather than URL equality",
			);

			let volatileFrameUrlReads = 0;
			const volatileFrame = {
				url() {
					volatileFrameUrlReads += 1;
					if (volatileFrameUrlReads > 1) {
						throw new Error("frame URL was read more than once");
					}
					return `${primaryBaseUrl}/${intendedHash}`;
				},
			};
			const volatile = makeAction({ frame: volatileFrame });
			assert.equal(
				volatile.lifecycle.invokeRouteVisitAction(
					volatile.visit,
					volatile.actionToken,
				),
				true,
			);
			volatile.page.emit("framenavigated", volatileFrame);
			assert.equal(
				volatileFrameUrlReads,
				1,
				"D75 and legacy ownership must share one frame.url() observation",
			);
			assert.equal(
				volatile.lifecycle.settleRouteVisitAction(
					volatile.visit,
					volatile.actionToken,
					"same-document-null",
				),
				true,
			);
			volatile.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
			assert.equal(
				volatile.lifecycle.certifyChangesVisit(volatile.visit, intendedHash),
				true,
				"the single frame URL observation must preserve legacy acceptance",
			);

			const unavailableFrame = {
				url() {
					throw new Error("raw-frame-url-secret");
				},
			};
			const unavailable = makeAction({ frame: unavailableFrame });
			assert.equal(
				unavailable.lifecycle.invokeRouteVisitAction(
					unavailable.visit,
					unavailable.actionToken,
				),
				true,
			);
			unavailable.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
			unavailable.page.emit("framenavigated", unavailableFrame);
			const unavailableEntry = unavailable.lifecycle.routeVisitActionDiagnostic(
				unavailable.visit,
			).frameEntries[0];
			assert.equal(unavailableEntry.targetMatch, true);
			assert.equal(unavailableEntry.actionFrameHashAvailable, false);
			assert.equal(unavailableEntry.actionTargetMatch, false);
			assert.equal(
				unavailable.lifecycle.settleRouteVisitAction(
					unavailable.visit,
					unavailable.actionToken,
					"same-document-null",
				),
				false,
			);
			assert.equal(
				unavailable.lifecycle.certifyChangesVisit(
					unavailable.visit,
					intendedHash,
				),
				false,
				"D77 forbids page.url() fallback from establishing exact frame identity",
			);

			const documentTransition = makeAction();
			assert.equal(
				documentTransition.lifecycle.invokeRouteVisitAction(
					documentTransition.visit,
					documentTransition.actionToken,
				),
				true,
			);
			const subframe = new FakeFrame(
				() => `${primaryBaseUrl}/#/timeline`,
			);
			documentTransition.page.emit(
				"request",
				new FakeRequest({ frame: subframe, navigation: false }),
			);
			const navigationRoot = new FakeRequest({
				frame: documentTransition.page.mainFrame(),
				navigation: true,
				resourceType: "document",
				url: `${primaryBaseUrl}/?token=raw-navigation-secret`,
			});
			documentTransition.page.emit("request", navigationRoot);
			documentTransition.page.emit("domcontentloaded");
			assert.equal(
				documentTransition.lifecycle.settleRouteVisitAction(
					documentTransition.visit,
					documentTransition.actionToken,
					classifyRouteVisitActionResult(new FakeResponse(navigationRoot)),
				),
				true,
			);
			const transitionAction =
				documentTransition.lifecycle.routeVisitActionDiagnostic(
					documentTransition.visit,
				);
			assert.deepEqual(
				{
					currentGeneration: transitionAction.currentGeneration,
					domContentLoadedCount: transitionAction.domContentLoadedCount,
					eligibility: transitionAction.eligibility,
					mainFrameNavigationRequestCount:
						transitionAction.mainFrameNavigationRequestCount,
					navigationRootCount: transitionAction.navigationRootCount,
					resultKind: transitionAction.resultKind,
					settlementGeneration: transitionAction.settlementGeneration,
				},
				{
					currentGeneration: 1,
					domContentLoadedCount: 1,
					eligibility: "ineligible",
					mainFrameNavigationRequestCount: 1,
					navigationRootCount: 1,
					resultKind: "document-response",
					settlementGeneration: 1,
				},
				"only main-frame document transition signals must increment D75 counters",
			);

			const overflow = makeAction();
			assert.equal(
				overflow.lifecycle.invokeRouteVisitAction(
					overflow.visit,
					overflow.actionToken,
				),
				true,
			);
			for (let index = 0; index < 5; index += 1) {
				overflow.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
				overflow.page.emit("framenavigated", overflow.page.mainFrame());
			}
			assert.equal(
				overflow.lifecycle.settleRouteVisitAction(
					overflow.visit,
					overflow.actionToken,
					"same-document-null",
				),
				false,
				"retired duplicate ownership stays retired while retaining its own safe result",
			);
			assert.equal(
				overflow.lifecycle.certifyChangesVisit(overflow.visit, intendedHash),
				false,
				"Candidate 1 must preserve duplicate-event retirement",
			);
			const overflowTrace = overflow.lifecycle.routeVisitDiagnostic(
				overflow.visit,
			);
			assert.equal(overflowTrace.frameEntryCount, 5);
			assert.equal(overflowTrace.frameEntries.length, 4);
			assert.equal(overflowTrace.overflowed, true);
			assert.equal(overflowTrace.action.phase, "retired");
			assert.equal(overflowTrace.action.resultKind, "same-document-null");
			assert.deepEqual(
				overflowTrace.frameEntries.map((entry) => entry.actionPhase),
				["invoked", "invoked", "retired", "retired"],
			);
			const serialized = JSON.stringify({
				overflowTrace,
				responseAction:
					responseCase.lifecycle.routeVisitActionDiagnostic(responseCase.visit),
				thrownAction: thrown.lifecycle.routeVisitActionDiagnostic(thrown.visit),
				transitionAction,
			});
			assert.doesNotMatch(
				serialized,
				/bootstrap-secret|raw-thrown-secret|raw-frame-url-secret|raw-navigation-secret|authorization|bearer|actor:|store path|store content|response body|requestUrl|http:\/\//i,
			);
			assert.doesNotMatch(serialized, /actionToken|\[object Object\]/);

			const reload = makeAction({
				actionClass: ineligibleActionClass,
				navigationKind: "reload",
				pageUrl: `${primaryBaseUrl}/${intendedHash}`,
			});
			assert.equal(
				reload.lifecycle.invokeRouteVisitAction(
					reload.visit,
					reload.actionToken,
				),
				true,
			);
			assert.equal(
				reload.lifecycle.settleRouteVisitAction(
					reload.visit,
					reload.actionToken,
					"same-document-null",
				),
				true,
			);
			reload.page.emit("framenavigated", reload.page.mainFrame());
			assert.equal(
				reload.lifecycle.certifyChangesVisit(reload.visit, intendedHash),
				true,
				"reload acceptance must remain unchanged and D75-ineligible",
			);
			assert.equal(
				reload.lifecycle.routeVisitActionDiagnostic(reload.visit).actionClass,
				ineligibleActionClass,
			);
			assert.equal(
				reload.lifecycle.routeVisitActionDiagnostic(reload.visit).eligibility,
				"ineligible",
			);
			return true;
		},
	);
	assert.equal(result, true);

	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const openStart = source.indexOf("const open = async (");
	const actionClassification = source.indexOf(
		"const routeVisitActionClass = classifyRouteVisitAction({",
		openStart,
	);
	const routeVisitActivation = source.indexOf(
		"requestLifecycle.activateRouteVisit(targetVisit",
		openStart,
	);
	assert.ok(
		actionClassification > openStart &&
			actionClassification < routeVisitActivation,
		"open() must classify the exact action synchronously before activation",
	);
	const navigationSlice = source.slice(
		routeVisitActivation,
		source.indexOf("await waitForCurrentRoute", routeVisitActivation),
	);
	assert.match(
		navigationSlice,
		/requestLifecycle\.invokeRouteVisitAction\([\s\S]*await page\.goto\(targetUrl[\s\S]*requestLifecycle\.settleRouteVisitAction/,
		"the production helper must mark and settle the exact inline page.goto invocation",
	);
	assert.match(
		navigationSlice,
		/catch \(error\)[\s\S]*"threw"[\s\S]*throw error/,
		"the exact thrown result must be recorded before rethrowing the identical error",
	);
});

test("D77 retains only one exact settled goto tail before certification", async () => {
	const result = await runD70BrowserSelftest(
		async ({ createProfileRequestLifecycle }) => {
			const primaryBaseUrl = "http://127.0.0.1:4173";
			const sourceHash =
				"#/changes?limit=100&order=change_id_asc&token=bootstrap-secret";
			const intendedHash =
				"#/changes/change%3Asha256%3Aaa/revisions/rev%3Asha256%3Abb?artifactHash=sha256%3Acc&limit=100&order=change_id_asc";
			const createAction = ({
				actionClass = "exact-detail-changes-goto",
				frame = null,
				navigationKind = "goto",
				source = sourceHash,
			} = {}) => {
				const page = new FakePage(`${primaryBaseUrl}/${source}`);
				if (frame !== null) page.setMainFrame(frame);
				const lifecycle = createProfileRequestLifecycle({
					page,
					primaryBaseUrl,
				});
				const visit = lifecycle.createRouteVisitIntent(intendedHash);
				const actionToken = lifecycle.activateRouteVisit(visit, {
					actionClass,
					capturedMainFrame: page.mainFrame(),
					navigationKind,
					sourceHash: page.url(),
				});
				return { actionToken, lifecycle, page, visit };
			};
			const invoke = (action) =>
				assert.equal(
					action.lifecycle.invokeRouteVisitAction(
						action.visit,
						action.actionToken,
					),
					true,
				);
			const emit = (
				action,
				hash = intendedHash,
				frame = action.page.mainFrame(),
			) => {
				action.page.setUrl(`${primaryBaseUrl}/${hash}`);
				action.page.emit("framenavigated", frame);
			};
			const settle = (action, resultKind = "same-document-null") =>
				assert.equal(
					action.lifecycle.settleRouteVisitAction(
						action.visit,
						action.actionToken,
						resultKind,
					),
					true,
				);
			const certify = (action) =>
				action.lifecycle.certifyChangesVisit(action.visit, intendedHash);

			const positive = createAction();
			invoke(positive);
			emit(positive);
			settle(positive);
			emit(positive);
			const positiveTrace =
				positive.lifecycle.routeVisitActionDiagnostic(positive.visit);
			assert.deepEqual(
				positiveTrace.frameEntries.map((entry) => entry.actionPhase),
				["invoked", "settled"],
			);
			assert.equal(
				certify(positive),
				true,
				"the exact settled event 2 must remain provisional until semantic certification",
			);
			assert.deepEqual(
				positiveTrace.frameEntries.map((entry) => ({
					actionCurrent: entry.actionCurrent,
					actionFrameHashAvailable: entry.actionFrameHashAvailable,
					actionTargetMatch: entry.actionTargetMatch,
					capturedFrameMatch: entry.capturedFrameMatch,
					eventOrdinal: entry.eventOrdinal,
					ownershipAfter: entry.ownershipAfter,
					ownershipBefore: entry.ownershipBefore,
					routeObservedAfter: entry.routeObservedAfter,
					visitStateAfter: entry.visitStateAfter,
				})),
				[
					{
						actionCurrent: true,
						actionFrameHashAvailable: true,
						actionTargetMatch: true,
						capturedFrameMatch: true,
						eventOrdinal: 1,
						ownershipAfter: false,
						ownershipBefore: true,
						routeObservedAfter: true,
						visitStateAfter: "pending",
					},
					{
						actionCurrent: true,
						actionFrameHashAvailable: true,
						actionTargetMatch: true,
						capturedFrameMatch: true,
						eventOrdinal: 2,
						ownershipAfter: false,
						ownershipBefore: false,
						routeObservedAfter: true,
						visitStateAfter: "pending",
					},
				],
				"event 2 must change no visit or ownership state",
			);

			for (const resultKind of [null, "document-response", "threw"]) {
				const oneEventInvalidResult = createAction();
				invoke(oneEventInvalidResult);
				emit(oneEventInvalidResult);
				if (resultKind !== null) {
					settle(oneEventInvalidResult, resultKind);
				}
				assert.equal(
					certify(oneEventInvalidResult),
					false,
					`one-event ${resultKind ?? "unsettled"} action must fail at certification`,
				);
			}

			const transitionAfterTail = createAction();
			invoke(transitionAfterTail);
			emit(transitionAfterTail);
			settle(transitionAfterTail);
			emit(transitionAfterTail);
			const postTailNavigationRoot = new FakeRequest({
				frame: transitionAfterTail.page.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			transitionAfterTail.page.emit("request", postTailNavigationRoot);
			transitionAfterTail.page.emit("domcontentloaded");
			transitionAfterTail.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
			assert.equal(
				certify(transitionAfterTail),
				false,
				"document movement after event 2 must fail at certification",
			);

			const semanticMismatchAfterTail = createAction();
			invoke(semanticMismatchAfterTail);
			emit(semanticMismatchAfterTail);
			settle(semanticMismatchAfterTail);
			emit(semanticMismatchAfterTail);
			assert.equal(
				semanticMismatchAfterTail.lifecycle.certifyChangesVisit(
					semanticMismatchAfterTail.visit,
					"#/timeline?limit=100",
				),
				false,
				"the tail must not replace semantic/intended equality",
			);

			const pageMismatchAfterTail = createAction();
			invoke(pageMismatchAfterTail);
			emit(pageMismatchAfterTail);
			settle(pageMismatchAfterTail);
			emit(pageMismatchAfterTail);
			pageMismatchAfterTail.page.setUrl(`${primaryBaseUrl}/#/timeline`);
			assert.equal(
				certify(pageMismatchAfterTail),
				false,
				"the tail must not replace page/semantic equality",
			);

			const firstAfterSettlement = createAction();
			invoke(firstAfterSettlement);
			settle(firstAfterSettlement);
			emit(firstAfterSettlement);
			assert.equal(
				certify(firstAfterSettlement),
				false,
				"a settled-phase event 1 is not the admitted settlement tail",
			);

			const secondBeforeSettlement = createAction();
			invoke(secondBeforeSettlement);
			emit(secondBeforeSettlement);
			emit(secondBeforeSettlement);
			assert.equal(
				secondBeforeSettlement.lifecycle.settleRouteVisitAction(
					secondBeforeSettlement.visit,
					secondBeforeSettlement.actionToken,
					"same-document-null",
				),
				false,
			);
			assert.equal(certify(secondBeforeSettlement), false);

			const thirdEvent = createAction();
			invoke(thirdEvent);
			emit(thirdEvent);
			settle(thirdEvent);
			emit(thirdEvent);
			emit(thirdEvent);
			assert.equal(certify(thirdEvent), false);

			const interveningMismatch = createAction();
			invoke(interveningMismatch);
			emit(interveningMismatch);
			settle(interveningMismatch);
			emit(interveningMismatch, "#/timeline?limit=100");
			interveningMismatch.page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
			assert.equal(
				certify(interveningMismatch),
				false,
				"final hash equality must not revive an intervening mismatch",
			);

			let frameUrlReads = 0;
			const unavailableTailFrame = {
				url() {
					frameUrlReads += 1;
					if (frameUrlReads === 2) throw new Error("tail frame unavailable");
					return `${primaryBaseUrl}/${intendedHash}`;
				},
			};
			const unavailableTail = createAction({ frame: unavailableTailFrame });
			invoke(unavailableTail);
			emit(unavailableTail);
			settle(unavailableTail);
			emit(unavailableTail);
			assert.equal(frameUrlReads, 2);
			assert.equal(certify(unavailableTail), false);

			const replacementFrame = createAction();
			invoke(replacementFrame);
			emit(replacementFrame);
			settle(replacementFrame);
			const newMainFrame = new FakeFrame(
				() => `${primaryBaseUrl}/${intendedHash}`,
			);
			replacementFrame.page.setMainFrame(newMainFrame);
			emit(replacementFrame, intendedHash, newMainFrame);
			assert.equal(certify(replacementFrame), false);

			for (const resultKind of ["document-response", "threw", null]) {
				const resultCase = createAction();
				invoke(resultCase);
				emit(resultCase);
				if (resultKind !== null) settle(resultCase, resultKind);
				emit(resultCase);
				assert.equal(
					certify(resultCase),
					false,
					`${resultKind ?? "unsettled"} must not admit the settled tail`,
				);
			}

			const sameSource = createAction({ source: intendedHash });
			invoke(sameSource);
			emit(sameSource);
			assert.equal(
				sameSource.lifecycle.settleRouteVisitAction(
					sameSource.visit,
					sameSource.actionToken,
					"same-document-null",
				),
				false,
			);
			emit(sameSource);
			assert.equal(certify(sameSource), false);

			const ineligible = createAction({ actionClass: "ineligible" });
			invoke(ineligible);
			emit(ineligible);
			settle(ineligible);
			emit(ineligible);
			assert.equal(certify(ineligible), false);

			const reloadTail = createAction({
				actionClass: "ineligible",
				navigationKind: "reload",
			});
			invoke(reloadTail);
			emit(reloadTail);
			settle(reloadTail);
			emit(reloadTail);
			assert.equal(certify(reloadTail), false);

			const unchangedReload = createAction({
				actionClass: "ineligible",
				navigationKind: "reload",
				source: intendedHash,
			});
			invoke(unchangedReload);
			settle(unchangedReload);
			emit(unchangedReload);
			assert.equal(
				certify(unchangedReload),
				true,
				"the existing one-event reload path must remain unchanged",
			);

			const replaced = createAction();
			invoke(replaced);
			emit(replaced);
			const replacementVisit =
				replaced.lifecycle.createRouteVisitIntent(intendedHash);
			replaced.lifecycle.activateRouteVisit(replacementVisit, {
				actionClass: "exact-detail-changes-goto",
				capturedMainFrame: replaced.page.mainFrame(),
				navigationKind: "goto",
				sourceHash: sourceHash,
			});
			assert.equal(
				replaced.lifecycle.settleRouteVisitAction(
					replaced.visit,
					replaced.actionToken,
					"same-document-null",
				),
				false,
			);
			assert.equal(certify(replaced), false);

			const documentTransition = createAction();
			invoke(documentTransition);
			emit(documentTransition);
			const navigationRoot = new FakeRequest({
				frame: documentTransition.page.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			documentTransition.page.emit("request", navigationRoot);
			documentTransition.page.emit("domcontentloaded");
			settle(documentTransition);
			emit(documentTransition);
			assert.equal(certify(documentTransition), false);

			const accepted = createAction();
			invoke(accepted);
			emit(accepted);
			settle(accepted);
			assert.equal(certify(accepted), true);
			emit(accepted);
			assert.equal(
				certify(accepted),
				false,
				"a post-certification callback must not reopen the closed action",
			);
			return true;
		},
	);
	assert.equal(result, true);
});

test("D78 publishes one closed repair-base proof after exact setup and reload", async () => {
	const expectedProof = {
		schema: "pointbreak.change-inspector-d77-repair-base-proof",
		version: 1,
		action: {
			actionClass: "exact-detail-changes-goto",
			navigationKind: "goto",
			resultKind: "same-document-null",
			sourceDiffersFromTarget: true,
			eventCount: 2,
			eventOrdinals: [1, 2],
			eventPhases: ["invoked", "settled"],
			capturedFrameMatches: [true, true],
			targetMatches: [true, true],
			actionCurrent: [true, true],
			visitStatesBefore: ["pending", "pending"],
			visitStatesAfter: ["pending", "pending"],
			routeObservedBefore: [false, true],
			routeObservedAfter: [true, true],
			ownershipBefore: [true, false],
			ownershipAfter: [false, false],
		},
		transition: {
			mainFrameNavigationRequestCount: 0,
			navigationRootCount: 0,
			domContentLoadedCount: 0,
			rootCommitCount: 0,
			generationUnchanged: true,
			overflowed: false,
		},
		certification: {
			passed: true,
			sameVisit: true,
			pendingState: true,
			changesHash: true,
			semanticMatchesIntended: true,
			pageMatchesSemantic: true,
			exactReadingReady: true,
			routeObserved: true,
		},
		reload: {
			passed: true,
			navigationKind: "reload",
			d77Eligible: false,
		},
		health: {
			lifecycleFailureCount: 0,
			unexpectedRequestFailureCount: 0,
			admissibleProfileSupersessionCount: 0,
			profileSupersessionAdmissionWithinBound: true,
		},
	};

	const observations = [];
	let loggingFails = false;
	const result = await runD70BrowserSelftest(
		async ({ createD78RepairBaseProof, createProfileRequestLifecycle, createRequestHealthSnapshot, recordFocusedRequestHealth, createDiagnostics }) => {
			assert.equal(
				typeof createD78RepairBaseProof,
				"function",
				"D78 Red: the production program must expose one private pure proof constructor",
			);

			const primaryBaseUrl = "http://127.0.0.1:4173";
			const sourceHash =
				"#/changes?limit=100&order=change_id_asc&token=bootstrap-secret";
			const intendedHash =
				"#/changes/change%3Asha256%3Aaa/revisions/rev%3Asha256%3Abb?artifactHash=sha256%3Acc&limit=100&order=change_id_asc";
			const createOpenResult = ({ reload }) => {
				const page = new FakePage(
					`${primaryBaseUrl}/${reload ? intendedHash : sourceHash}`,
				);
				const lifecycle = createProfileRequestLifecycle({
					page,
					primaryBaseUrl,
				});
				const visit = lifecycle.createRouteVisitIntent(intendedHash);
				const actionToken = lifecycle.activateRouteVisit(visit, {
					actionClass: reload ? "ineligible" : "exact-detail-changes-goto",
					capturedMainFrame: page.mainFrame(),
					navigationKind: reload ? "reload" : "goto",
					sourceHash: page.url(),
				});
				assert.equal(
					lifecycle.invokeRouteVisitAction(visit, actionToken),
					true,
				);
				page.setUrl(`${primaryBaseUrl}/${intendedHash}`);
				page.emit("framenavigated", page.mainFrame());
				assert.equal(
					lifecycle.settleRouteVisitAction(
						visit,
						actionToken,
						reload ? "document-response" : "same-document-null",
					),
					true,
				);
				if (!reload) page.emit("framenavigated", page.mainFrame());
				const routeVisitAction = lifecycle.routeVisitActionDiagnostic(visit);
				const routeVisitCertification = {
					passed: lifecycle.certifyChangesVisit(visit, intendedHash),
					sameVisit: routeVisitAction.current,
					pendingState: routeVisitAction.frameEntries.every(
						(entry) =>
							entry.visitStateBefore === "pending" &&
							entry.visitStateAfter === "pending",
					),
					changesHash: true,
					semanticMatchesIntended: true,
					pageMatchesSemantic: true,
					exactReadingReady: true,
					routeObserved:
						routeVisitAction.frameEntries.at(-1)?.routeObservedAfter === true,
				};
				return {
					navigationKind: reload ? "reload" : "goto",
					routeVisitAction,
					routeVisitCertification,
				};
			};
			const input = {
				setupOpen: createOpenResult({ reload: false }),
				reloadOpen: createOpenResult({ reload: true }),
				health: {
					requestLifecycleFailureCount: 0,
					unexpectedRequestFailureCount: 0,
					admissibleProfileSupersessionCount: 0,
					profileSupersessionAdmissionWithinBound: true,
				},
			};
			const proof = createD78RepairBaseProof(input);
			assert.deepEqual(proof, expectedProof);
			const serialized = JSON.stringify(proof);
			assert.doesNotMatch(
				serialized,
				/token|visitId|ownedVisit|currentVisit|sourceHash|intendedHash|frameHash|pageHash|semanticHash|requestUrl|responseBody|capability|actor|storePath|storeContent|rawContent|error|\[object Object\]|http:\/\//i,
			);

			const rejects = (label, mutate) => {
				const candidate = structuredClone(input);
				mutate(candidate);
				assert.throws(
					() => createD78RepairBaseProof(candidate),
					/D78 repair-base proof/i,
					label,
				);
			};
			rejects("one event", (candidate) => {
				candidate.setupOpen.routeVisitAction.frameEntryCount = 1;
				candidate.setupOpen.routeVisitAction.frameEntries.length = 1;
			});
			rejects("zero events", (candidate) => {
				candidate.setupOpen.routeVisitAction.frameEntryCount = 0;
				candidate.setupOpen.routeVisitAction.frameEntries.length = 0;
			});
			rejects("three events", (candidate) => {
				const tail = structuredClone(
					candidate.setupOpen.routeVisitAction.frameEntries[1],
				);
				tail.eventOrdinal = 3;
				candidate.setupOpen.routeVisitAction.frameEntryCount = 3;
				candidate.setupOpen.routeVisitAction.frameEntries.push(tail);
			});
			rejects("reordered events", (candidate) => {
				candidate.setupOpen.routeVisitAction.frameEntries.reverse();
			});
			rejects("repeated ordinal", (candidate) => {
				candidate.setupOpen.routeVisitAction.frameEntries[1].eventOrdinal = 1;
			});
			rejects("target mismatch", (candidate) => {
				candidate.setupOpen.routeVisitAction.frameEntries[1].actionTargetMatch = false;
			});
			rejects("unavailable captured frame", (candidate) => {
				candidate.setupOpen.routeVisitAction.frameEntries[1].actionFrameHashAvailable = false;
			});
			rejects("stale action", (candidate) => {
				candidate.setupOpen.routeVisitAction.current = false;
			});
			rejects("request transition", (candidate) => {
				candidate.setupOpen.routeVisitAction.mainFrameNavigationRequestCount = 1;
			});
			rejects("root commit", (candidate) => {
				candidate.setupOpen.routeVisitAction.frameEntries[0].root.commitCount = 1;
			});
			rejects("generation movement", (candidate) => {
				candidate.setupOpen.routeVisitAction.currentGeneration += 1;
			});
			rejects("failed certification", (candidate) => {
				candidate.setupOpen.routeVisitCertification.exactReadingReady = false;
			});
			rejects("changed reload", (candidate) => {
				candidate.reloadOpen.navigationKind = "goto";
			});
			rejects("D77-eligible reload", (candidate) => {
				candidate.reloadOpen.routeVisitAction.actionClass =
					"exact-detail-changes-goto";
			});
			rejects("failed reload certification", (candidate) => {
				candidate.reloadOpen.routeVisitCertification.passed = false;
			});
			rejects("lifecycle failure", (candidate) => {
				candidate.health.requestLifecycleFailureCount = 1;
			});
			rejects("unexpected request failure", (candidate) => {
				candidate.health.unexpectedRequestFailureCount = 1;
			});
			rejects("admissible failure", (candidate) => {
				candidate.health.admissibleProfileSupersessionCount = 1;
			});
			rejects("admission overflow", (candidate) => {
				candidate.health.profileSupersessionAdmissionWithinBound = false;
			});
			const observe = (mutate, expectedCode, expectedError = /D78 repair-base proof/) => {
				const candidate = structuredClone(input);
				mutate(candidate);
				observations.length = 0;
				assert.throws(() => createD78RepairBaseProof(candidate), expectedError);
				assert.equal(observations.length, 1);
				const line = observations[0];
				assert.ok(Buffer.byteLength(`${line}\n`) <= 4096);
				assert.ok(line.startsWith("POINTBREAK_D78_FAILURE="));
				const diagnostic = JSON.parse(line.slice("POINTBREAK_D78_FAILURE=".length));
				assert.equal(diagnostic.schema, "pointbreak.browser-d78-reload-failure.v1");
				assert.equal(Object.keys(diagnostic.checks).length, 18);
				assert.equal(diagnostic.checks[expectedCode], false);
				assert.doesNotMatch(line, /bootstrap-secret|PRIVATE-MARKER|http:\/\/|sha256:|responseBody|visitId|capability/);
				return diagnostic;
			};
			const negatives = [
				["navigationReload", (c) => { c.reloadOpen.navigationKind = "goto"; }],
				["actionSchema", (c) => { c.reloadOpen.routeVisitAction.schema = "unknown"; }],
				["actionVersion", (c) => { c.reloadOpen.routeVisitAction.version = 2; }],
				["actionClassIneligible", (c) => { c.reloadOpen.routeVisitAction.actionClass = "exact-detail-changes-goto"; }],
				["eligibilityIneligible", (c) => { c.reloadOpen.routeVisitAction.eligibility = "eligible"; }],
				["phaseSettled", (c) => { c.reloadOpen.routeVisitAction.phase = "invoked"; }],
				["resultAllowed", (c) => { c.reloadOpen.routeVisitAction.resultKind = "unknown"; }],
				["current", (c) => { c.reloadOpen.routeVisitAction.current = false; }],
				["capturedMainFrame", (c) => { c.reloadOpen.routeVisitAction.capturedMainFrame = false; }],
				["sourceMatchesTarget", (c) => { c.reloadOpen.routeVisitAction.sourceHash = "PRIVATE-MARKER"; }],
				["frameArray", (c) => { c.reloadOpen.routeVisitAction.frameEntries = {}; }],
				["frameNonempty", (c) => { c.reloadOpen.routeVisitAction.frameEntries = []; }],
				["framesReload", (c) => { c.reloadOpen.routeVisitAction.frameEntries = [{ navigationKind: "goto" }]; }],
				["certificationPassed", (c) => { c.reloadOpen.routeVisitCertification.passed = false; }],
				["lifecycleZero", (c) => { c.health.requestLifecycleFailureCount = 1; }],
				["unexpectedZero", (c) => { c.health.unexpectedRequestFailureCount = 1; }],
				["admissibleZero", (c) => { c.health.admissibleProfileSupersessionCount = 1; }],
				["admissionWithinBound", (c) => { c.health.profileSupersessionAdmissionWithinBound = false; }],
			];
			for (const [code, mutate] of negatives) observe(mutate, code);
			for (const key of Object.keys(input.reloadOpen.routeVisitCertification)) {
				const diagnostic = observe((c) => { c.reloadOpen.routeVisitCertification[key] = false; }, "certificationPassed");
				assert.equal(diagnostic.certification[key], false);
			}
			assert.equal(observe((c) => { delete c.reloadOpen; }, "navigationReload").states.reload, "missing");
			assert.equal(observe((c) => { c.reloadOpen.routeVisitAction = null; }, "actionSchema").states.action, "null");
			assert.equal(observe((c) => { delete c.health; }, "lifecycleZero").states.health, "missing");
			const malformed = observe((c) => { c.reloadOpen.routeVisitAction.frameEntries = [null]; }, "framesReload", TypeError);
			assert.equal(malformed.states.frameKindMissing, true);
			assert.equal(malformed.states.frameKindWrongType, true);
			const wrongTypes = observe((c) => {
				c.reloadOpen.routeVisitCertification.pendingState = { body: "PRIVATE-MARKER" };
				c.health.requestLifecycleFailureCount = "PRIVATE-MARKER";
				c.health.unexpectedRequestFailureCount = null;
				c.health.admissibleProfileSupersessionCount = Number.NaN;
				c.health.profileSupersessionAdmissionWithinBound = [];
			}, "certificationPassed");
			assert.deepEqual(wrongTypes.health, { requestLifecycleFailureCount: "string", unexpectedRequestFailureCount: "null", admissibleProfileSupersessionCount: "nonfinite", profileSupersessionAdmissionWithinBound: "array" });
			assert.equal(wrongTypes.certification.pendingState, "object");
			const complete = observe((c) => {
				for (const [, mutate] of negatives) mutate(c);
				c.reloadOpen.routeVisitAction.frameEntries = {};
				const marker = "PRIVATE-MARKER".repeat(10000);
				Object.assign(c.reloadOpen.routeVisitAction, { schema: marker, resultKind: marker, visitId: marker, sourceHash: marker, intendedHash: `${marker}different`, responseBody: marker });
				for (const key of Object.keys(c.reloadOpen.routeVisitCertification)) c.reloadOpen.routeVisitCertification[key] = false;
				c.health.requestLifecycleFailureCount = Number.MAX_VALUE;
				c.health.unexpectedRequestFailureCount = -Number.MAX_VALUE;
				c.health.admissibleProfileSupersessionCount = 1.2345678901234567e123;
			}, "navigationReload");
			assert.equal(Object.values(complete.checks).every((value) => value === false), true);
			assert.equal(Object.values(complete.certification).every((value) => value === false), true);
			assert.equal(complete.health.requestLifecycleFailureCount, Number.MAX_VALUE);
			const sentinel = new TypeError("original accessor failure");
			observe((c) => { Object.defineProperty(c.reloadOpen.routeVisitAction, "phase", { get() { throw sentinel; } }); }, "phaseSettled", (error) => error === sentinel);
			// A short-circuited accessor must not be evaluated by failure observation.
			observe((c) => {
				c.reloadOpen.navigationKind = "goto";
				Object.defineProperty(c.reloadOpen.routeVisitAction, "phase", { get() { assert.fail("observer invoked an accessor"); } });
			}, "navigationReload");
			const inaccessible = structuredClone(input);
			inaccessible.health.requestLifecycleFailureCount = 1;
			inaccessible.health = new Proxy(inaccessible.health, {
				getOwnPropertyDescriptor() { throw new Error("PRIVATE-MARKER"); },
			});
			observations.length = 0;
			assert.throws(() => createD78RepairBaseProof(inaccessible), /D78 repair-base proof reload or health/);
			assert.deepEqual(JSON.parse(observations[0].slice("POINTBREAK_D78_FAILURE=".length)), {
				schema: "pointbreak.browser-d78-reload-failure.v1", status: "unavailable",
			});
			assert.equal(observations.length, 1);
			observations.length = 0;
			loggingFails = true;
			try { rejects("logger failure retains rejection", (c) => { c.health.requestLifecycleFailureCount = 1; }); }
			finally { loggingFails = false; }
			assert.equal(observations.length, 0);
			observations.length = 0;
			assert.deepEqual(createD78RepairBaseProof(input), expectedProof);
			assert.equal(observations.length, 0, "passing proofs must not emit failure observations");

			// Match the pinned runner's VM boundary: no forwarded/injected console.
			const vmSource = await renderBrowserProgram(
				'({mode: "full", server: {baseUrl: "http://127.0.0.1:4173"}, __pointbreakD70Selftest: selftestHook})',
			);
			const vmProof = runInNewContext(`(${vmSource}\n)`, {
				selftestHook: ({ createD78RepairBaseProof: proof }) => proof,
			});
			const transported = (mutate, expectedCode, expectedError) => {
				const candidate = structuredClone(input);
				mutate(candidate);
				let rejected;
				assert.throws(() => vmProof(candidate), (error) => { rejected = error; return true; });
				if (expectedError) assert.equal(rejected, expectedError);
				assert.equal(rejected.name, expectedError?.name ?? "Error");
				const text = String(rejected);
				assert.ok(text.startsWith(expectedError ? `${expectedError.name}: original VM accessor failure\n` : "Error: D78 repair-base proof reload or health did not match the closed contract\n"));
				const lines = text.split("\n");
				assert.equal(lines.length, 2);
				assert.ok(lines[1].startsWith("POINTBREAK_D78_FAILURE="));
				assert.ok(Buffer.byteLength(`${lines[1]}\n`) <= 4096);
				assert.doesNotMatch(lines[1], /PRIVATE-MARKER|bootstrap-secret|http:\/\/|sha256:|responseBody|visitId|capability/);
				const diagnostic = JSON.parse(lines[1].slice("POINTBREAK_D78_FAILURE=".length));
				if (expectedCode) {
					assert.equal(Object.keys(diagnostic.checks).length, 18);
					assert.equal(diagnostic.checks[expectedCode], false);
				}
				return diagnostic;
			};
			const requestFailure = {
				method: "GET", resourceType: "fetch", url: `${primaryBaseUrl}/api/v2/profile`,
				error: "net::ERR_ABORTED",
				attribution: {
					lifecyclePhase: "active", requestState: "outstanding", clientRecordStatus: "present",
					originCategory: "primary-origin", initiator: "main-frame", retired: false,
					documentGeneration: 1, terminalDocumentGeneration: 2,
					routeVisitId: 3, terminalRouteVisitId: 4,
				},
				clientSupersession: {
					lookupStatus: "complete", signalBearing: true, reason: "superseded", abortCaller: "route-generation",
					sourceRouteEventKind: "hashchange", abortRouteEventKind: "hashchange", sourceRouteEventLive: false,
					fetchTerminalAtAbort: "pending", bodyTerminalAtAbort: "pending",
					fetchTerminal: "fetch-reject-after-signal", bodyTerminal: "pending", dispatchOpen: true,
					sourceHash: "PRIVATE-MARKER-source", observedSourceHash: "PRIVATE-MARKER-source",
					abortHash: "PRIVATE-MARKER-target", terminalHash: "PRIVATE-MARKER-target",
				},
			};
			const failedHealth = (failures) => recordFocusedRequestHealth({
				diagnostics: createDiagnostics(), requestLifecycleFailures: [], primaryBaseUrl,
				requestHealth: createRequestHealthSnapshot({
					requestFailures: failures, isAdmissibleRequestFailure: () => false,
				}),
			});
			const sample = transported((c) => { c.health = failedHealth([requestFailure]); }, "unexpectedZero");
			assert.equal(sample.health.unexpectedRequestFailureCount, 1);
			assert.deepEqual(sample.unexpectedRequest, {
				sampleCount: 1, omittedCount: 0,
				method: "GET", resourceType: "fetch", endpoint: "profile", error: "net::ERR_ABORTED",
				lifecyclePhase: "active", requestState: "outstanding", clientRecordStatus: "present",
				originCategory: "primary-origin", initiator: "main-frame", retired: false,
				sameDocument: false, sameVisit: false,
				lookupStatus: "complete", signalBearing: true, reason: "superseded", abortCaller: "route-generation",
				sourceEvent: "hashchange", abortEvent: "hashchange", sourceEventLive: false, dispatchOpen: true,
				fetchAtAbort: "pending", bodyAtAbort: "pending", fetchTerminal: "fetch-reject-after-signal", bodyTerminal: "pending",
				sourceMatchesObserved: true, abortMatchesTerminal: true, sourceMatchesAbort: false,
			});
			assert.equal(transported((c) => {
				c.health = failedHealth([requestFailure, { ...requestFailure, error: "PRIVATE-MARKER" }]);
			}, "unexpectedZero").unexpectedRequest.omittedCount, 1);
			const unknown = transported((c) => {
				const privateValue = "PRIVATE-MARKER".repeat(10000);
				c.health = failedHealth([{ method: privateValue, resourceType: privateValue, url: privateValue, error: privateValue }]);
			}, "unexpectedZero").unexpectedRequest;
			assert.equal(unknown.method, "other");
			assert.equal(unknown.endpoint, "other");
			assert.equal(unknown.error, "other");
			assert.equal(unknown.sameDocument, "unavailable");
			assert.equal(unknown.sameVisit, "unavailable");
			assert.equal(transported((c) => {
				c.health = failedHealth([requestFailure]);
				Object.defineProperty(c.health.unexpectedRequestFailure, "method", { get() { assert.fail("diagnostic invoked a request getter"); } });
			}, "unexpectedZero").unexpectedRequest.method, "unreadable");
			assert.deepEqual(transported((c) => {
				c.health.unexpectedRequestFailureCount = 1;
			}, "unexpectedZero").unexpectedRequest, { sampleCount: 0, omittedCount: 1 });
			const poisoned = transported((c) => {
				c.health = failedHealth([requestFailure]);
				c.health.unexpectedRequestFailure = new Proxy({}, {
					getOwnPropertyDescriptor() { throw new Error("PRIVATE-MARKER"); },
				});
			});
			assert.deepEqual(poisoned, { schema: "pointbreak.browser-d78-reload-failure.v1", status: "unavailable" });
			const withObservation = structuredClone(input);
			Object.assign(withObservation.health, {
				unexpectedRequestFailure: requestFailure, primaryBaseUrl,
			});
			assert.deepEqual(JSON.parse(JSON.stringify(vmProof(withObservation))), expectedProof,
				"observation inputs must not alter acceptance or the successful proof");
			for (const [code, mutate] of negatives) transported(mutate, code);
			const vmComplete = transported((c) => {
				for (const [, mutate] of negatives) mutate(c);
				c.reloadOpen.routeVisitAction.frameEntries = {};
				c.reloadOpen.routeVisitAction.sourceHash = "PRIVATE-MARKER".repeat(10000);
			}, "navigationReload");
			assert.equal(Object.values(vmComplete.checks).every((value) => value === false), true);
			assert.equal(transported((c) => { delete c.health; }, "lifecycleZero").states.health, "missing");
			const vmSentinel = new TypeError("original VM accessor failure");
			transported((c) => {
				Object.defineProperty(c.reloadOpen.routeVisitAction, "phase", { get() { throw vmSentinel; } });
			}, "phaseSettled", vmSentinel);
			assert.deepEqual(transported((c) => {
				c.health.requestLifecycleFailureCount = 1;
				c.health = new Proxy(c.health, { getOwnPropertyDescriptor() { throw new Error("PRIVATE-MARKER"); } });
			}), { schema: "pointbreak.browser-d78-reload-failure.v1", status: "unavailable" });
			for (const accessor of [false, true]) {
				let gets = 0, sets = 0;
				const immutable = new TypeError("original immutable failure");
				const descriptor = accessor
					? { configurable: true, get() { gets++; return "original immutable failure"; }, set() { sets++; } }
					: { value: "original immutable failure", writable: false, configurable: false };
				Object.defineProperty(immutable, "message", descriptor);
				const beforeMessage = Object.getOwnPropertyDescriptor(immutable, "message");
				const candidate = structuredClone(input);
				Object.defineProperty(candidate.reloadOpen.routeVisitAction, "phase", { get() { throw immutable; } });
				assert.throws(() => vmProof(candidate), (error) => error === immutable);
				assert.equal(gets, 0, "carrier must not invoke a message getter");
				assert.equal(sets, 0, "carrier must not invoke a message setter");
				assert.deepEqual(Object.getOwnPropertyDescriptor(immutable, "message"), beforeMessage);
				assert.equal(String(immutable), "TypeError: original immutable failure");
			}
			assert.deepEqual(JSON.parse(JSON.stringify(vmProof(input))), expectedProof);

			return true;
		},
		{ error: (line) => { if (loggingFails) throw new Error("logger unavailable"); observations.push(line); } },
	);
	assert.equal(result, true);

	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	assert.equal(
		(browser.match(/POINTBREAK_D78_OPEN_PROOF_BEGIN/g) ?? []).length,
		1,
	);
	assert.equal(
		(browser.match(/POINTBREAK_D78_BASE_PROOF_BEGIN/g) ?? []).length,
		1,
	);
	const openProof = browser.indexOf("POINTBREAK_D78_OPEN_PROOF_BEGIN");
	const certification = browser.indexOf(
		"requestLifecycle.certifyChangesVisit(targetVisit, semanticHash)",
		openProof,
	);
	assert.ok(
		openProof >= 0 && certification > openProof,
		"the successful action snapshot must be retained immediately around certification",
	);
	const baseProof = browser.indexOf("POINTBREAK_D78_BASE_PROOF_BEGIN");
	const focusedHealth = browser.lastIndexOf(
		"recordCurrentFocusedRequestHealth();",
		baseProof,
	);
	const report = browser.indexOf("diagnostics.result(", baseProof);
	assert.ok(
		focusedHealth >= 0 && baseProof > focusedHealth && report > baseProof,
		"the base proof must use setup/reload and shared health before report construction",
	);

	const shellBridgeStart = shell.indexOf(
		"POINTBREAK_D78_PROOF_VALIDATION_BEGIN",
	);
	const shellBridgeEnd = shell.indexOf(
		"POINTBREAK_D78_PROOF_VALIDATION_END",
		shellBridgeStart,
	);
	assert.ok(shellBridgeStart >= 0 && shellBridgeEnd > shellBridgeStart);
	const shellBridge = shell.slice(shellBridgeStart, shellBridgeEnd);
	const shellBridgeLineStart = shell.lastIndexOf("\n", shellBridgeStart) + 1;
	const shellBridgeLineEnd = shell.indexOf("\n", shellBridgeEnd);
	assert.ok(
		shellBridgeLineStart >= 0 && shellBridgeLineEnd > shellBridgeLineStart,
	);
	const shellValidationBlock = shell.slice(
		shellBridgeLineStart,
		shellBridgeLineEnd,
	);
	assert.match(shellBridge, /repairBaseProof/);
	assert.match(shellBridge, /has\("repairBaseProof"\) \| not/);
	assert.match(shellBridge, /repair_base_proof_occurrences/);
	assert.ok(
		shellBridgeStart < shell.indexOf('if [ "$mode" != "full" ]; then'),
		"full and every focused mode must reject a proof outside the base mode",
	);
	const proofValidation = shellBridge.indexOf("jq -cer");
	const receiptConstruction = shell.indexOf('shakedown_receipt="$(jq -cn');
	const cleanup = shell.indexOf("cleanup strict", receiptConstruction);
	const proofCopy = shell.indexOf("POINTBREAK_D78_PROOF_COPY_BEGIN");
	assert.ok(
		proofValidation >= 0 &&
			shellBridgeStart + proofValidation < receiptConstruction &&
			proofCopy > receiptConstruction &&
			cleanup > proofCopy,
		"proof validation/copy must precede strict cleanup and terminal publication",
	);
	assert.match(
		shell.slice(proofCopy, cleanup),
		/\+ \{repairBaseProof: \$repairBaseProof\}/,
	);
	const filterMatch = shellBridge.match(
		/jq -cer '([\s\S]*?)' "\$browser_result"/,
	);
	assert.ok(
		filterMatch,
		"the exact production jq proof predicate must be extractable",
	);
	const runProofFilter = async (input) => {
		const child = spawn("jq", ["-ce", filterMatch[1]]);
		let stdout = "";
		let stderr = "";
		child.stdout.on("data", (chunk) => {
			stdout += chunk;
		});
		child.stderr.on("data", (chunk) => {
			stderr += chunk;
		});
		child.stdin.end(`${JSON.stringify(input)}\n`);
		const code = await new Promise((resolve, reject) => {
			child.once("error", reject);
			child.once("exit", resolve);
		});
		return { code, stderr, stdout };
	};
	const acceptedByShell = await runProofFilter({
		repairBaseProof: expectedProof,
	});
	assert.equal(acceptedByShell.code, 0, acceptedByShell.stderr);
	assert.deepEqual(JSON.parse(acceptedByShell.stdout), expectedProof);
	for (const invalid of [
		{},
		{
			repairBaseProof: {
				...expectedProof,
				extra: true,
			},
		},
		{
			repairBaseProof: {
				...expectedProof,
				action: {
					...expectedProof.action,
					eventPhases: ["settled", "invoked"],
				},
			},
		},
	]) {
		assert.notEqual(
			(await runProofFilter(invalid)).code,
			0,
			"the production shell predicate must reject missing, extra, or reordered proof",
		);
	}

	const shellValidationProgram = `set -euo pipefail
die() { printf '%s\\n' "$*" >&2; exit 1; }
mode="$1"
browser_result="$2"
${shellValidationBlock}
printf '%s\\n' "$repair_base_proof_json"
`;
	const shellValidationRoot = await mkdtemp(
		join(tmpdir(), "pointbreak-d78-shell-"),
	);
	const shellValidationResult = join(shellValidationRoot, "browser-result.json");
	const runShellValidation = async (mode, bytes) => {
		await writeFile(shellValidationResult, bytes);
		const child = spawn("bash", [
			"-c",
			shellValidationProgram,
			"d78-shell-validation",
			mode,
			shellValidationResult,
		]);
		let stdout = "";
		let stderr = "";
		child.stdout.on("data", (chunk) => {
			stdout += chunk;
		});
		child.stderr.on("data", (chunk) => {
			stderr += chunk;
		});
		const code = await new Promise((resolve, reject) => {
			child.once("error", reject);
			child.once("exit", resolve);
		});
		return { code, stderr, stdout };
	};
	const proofBytes = JSON.stringify(expectedProof);
	try {
		const acceptedBase = await runShellValidation(
			"shakedown",
			`${JSON.stringify({ repairBaseProof: expectedProof })}\n`,
		);
		assert.equal(acceptedBase.code, 0, acceptedBase.stderr);
		assert.deepEqual(JSON.parse(acceptedBase.stdout), expectedProof);
		assert.notEqual(
			(await runShellValidation("shakedown", "{}\n")).code,
			0,
			"base mode must reject a missing proof",
		);
		assert.notEqual(
			(
				await runShellValidation(
					"shakedown",
					`{"repairBaseProof":${proofBytes},"repairBaseProof":${proofBytes}}\n`,
				)
			).code,
			0,
			"base mode must reject duplicate raw proof keys",
		);

		for (const mode of [
			"shakedown-timeline-boundary",
			"shakedown-exact-history-focus",
			"shakedown-return-destinations",
			"full",
		]) {
			assert.notEqual(
				(
					await runShellValidation(
						mode,
						`${JSON.stringify({ repairBaseProof: expectedProof })}\n`,
					)
				).code,
				0,
				`${mode} must reject a repair-base proof`,
			);
			const acceptedWithoutProof = await runShellValidation(mode, "{}\n");
			assert.equal(
				acceptedWithoutProof.code,
				0,
				acceptedWithoutProof.stderr,
			);
			assert.equal(acceptedWithoutProof.stdout.trim(), "null");
		}
	} finally {
		await rm(shellValidationRoot, { recursive: true, force: true });
	}
});


function createBoundProfileTransition({
	createProfileRequestLifecycle,
	timers = new ManualTimers(),
	onRequestFailure = () => {},
	sourceUrl =
		"http://127.0.0.1:4173/#/changes?limit=100&order=change_id_asc",
	targetHash = "#/timeline?limit=100&order=desc",
} = {}) {
	const page = new FakePage(sourceUrl);
	const lifecycleFailures = [];
	const requestFailures = [];
	const lifecycle = createProfileRequestLifecycle({
		page,
		primaryBaseUrl: "http://127.0.0.1:4173",
		now: () => timers.now,
		setTimer: timers.setTimeout,
		clearTimer: timers.clearTimeout,
		onLifecycleFailure: (failure) => lifecycleFailures.push(failure),
		onRequestFailure: (failure) => {
			requestFailures.push(failure);
			onRequestFailure(failure);
		},
	});
	const visit = lifecycle.createRouteVisitIntent(
		"#/changes?limit=100&order=change_id_asc",
	);
	lifecycle.activateRouteVisit(visit);
	const request = new FakeRequest({ frame: page.mainFrame() });
	page.emit("request", request);
	assert.equal(lifecycle.certifyChangesVisit(visit, visit.intendedHash), true);
	const arm = lifecycle.snapshotProfileArm({
		arm: "optional",
		targetHash,
	});
	assert.equal(arm.candidates.length, 1);
	assert.ok(arm.transition);
	arm.transition.destinationSucceeded = true;
	return {
		arm,
		lifecycle,
		lifecycleFailures,
		page,
		request,
		requestFailures,
		timers,
	};
}

async function processTable() {
	const child = spawn("ps", ["-ax", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "lstart="]);
	let stdout = "";
	let stderr = "";
	child.stdout.on("data", (chunk) => {
		stdout += chunk;
	});
	child.stderr.on("data", (chunk) => {
		stderr += chunk;
	});
	const code = await new Promise((resolve, reject) => {
		child.once("error", reject);
		child.once("exit", resolve);
	});
	assert.equal(code, 0, `ps process-table query failed: ${stderr}`);
	return stdout
		.trim()
		.split("\n")
		.filter(Boolean)
		.map((line) => {
			const [pid, parentPid, processGroupId, ...startedAt] = line.trim().split(/\s+/);
			return { parentPid: Number(parentPid), pid: Number(pid), processGroupId: Number(processGroupId), startedAt: startedAt.join(" ") };
		});
}

function sameSelftestProcess(left, right) {
	return left.pid === right.pid && left.processGroupId === right.processGroupId
		&& left.startedAt !== "" && left.startedAt === right.startedAt;
}

function refreshD70GroupWitnesses(groups, processes) {
	for (const [group, remembered] of groups) {
		const members = processes.filter((entry) => entry.processGroupId === group);
		if (members.length === 0) {
			groups.delete(group); // A retired group must never enroll a reused PGID.
			continue;
		}
		assert.ok(members.some((entry) => remembered.some((old) => sameSelftestProcess(entry, old))),
			`selftest group ${group} identity changed; refusing to signal it`);
		groups.set(group, members);
	}
}

async function retireD70SelftestGroups(groups, supervisorPid) {
	const current = await processTable();
	refreshD70GroupWitnesses(groups, current);
	// A marker assertion may fail before the stage receipt is read. A live,
	// identity-bound supervisor also proves ownership of its direct child groups.
	if (groups.get(supervisorPid)?.some((entry) => entry.pid === supervisorPid)) {
		for (const entry of current) {
			if (entry.parentPid === supervisorPid && entry.pid === entry.processGroupId) {
				groups.set(entry.processGroupId, current.filter((member) => member.processGroupId === entry.processGroupId));
			}
		}
	}
	const ownedGroups = [...groups.keys()];
	const before = current.filter((entry) => groups.has(entry.processGroupId));
	const signals = [];
	for (const signal of ["SIGTERM", "SIGKILL"]) {
		refreshD70GroupWitnesses(groups, await processTable());
		for (const group of groups.keys()) {
			try {
				process.kill(-group, signal);
				signals.push({ group, signal });
			} catch (error) {
				if (error?.code !== "ESRCH") throw error;
			}
		}
		for (let attempt = 0; attempt < 20; attempt += 1) {
			const processes = await processTable();
			refreshD70GroupWitnesses(groups, processes);
			if (groups.size === 0) return { groups: ownedGroups, before, after: [], signals };
			await delay(50);
		}
	}
	assert.fail("test-owned stage processes survived failure cleanup");
}

async function runD70ShellSelftest(
	t,
	caseName,
	{ signal = null, timeoutMs = 6_000, afterLaunch = () => {} } = {},
) {
	const root = await mkdtemp(join(tmpdir(), `pointbreak-d70-${caseName}-`));
	const startedAt = Date.now();
	const script = new URL(
		"./change-inspector-browser-verify.sh",
		import.meta.url,
	).pathname;
	const child = spawn(
		process.env.POINTBREAK_BROWSER_STAGE_SELFTEST_BASH ?? "bash",
		[script],
		{
			env: {
				...process.env,
				POINTBREAK_BROWSER_STAGE_SELFTEST: "1",
				POINTBREAK_BROWSER_STAGE_SELFTEST_CASE: caseName,
				POINTBREAK_BROWSER_STAGE_SELFTEST_ROOT: root,
			},
			stdio: ["ignore", "pipe", "pipe"],
			detached: true,
		},
	);
	const groups = new Map();
	let ownershipEstablished = false;
	// Run only after the test's retirement assertions, so this safety cleanup
	// cannot turn a broken shell cleanup into a passing product assertion.
	t.after(async () => {
		if (!ownershipEstablished) {
			child.kill("SIGTERM"); // ChildProcess retains the actual spawned handle.
			assert.fail("selftest supervisor ownership was not established");
		}
		return retireD70SelftestGroups(groups, child.pid);
	});
	const exited = new Promise((resolve, reject) => {
		child.once("error", reject);
		child.once("exit", (code, exitSignal) => resolve({ code, signal: exitSignal }));
	});
	// Observe spawn errors even if readiness throws before awaiting completion.
	void exited.catch(() => {});
	let stdout = "";
	let stderr = "";
	child.stdout.on("data", (chunk) => {
		stdout += chunk;
	});
	child.stderr.on("data", (chunk) => {
		stderr += chunk;
	});
	const supervisor = (await processTable()).filter((entry) => entry.processGroupId === child.pid);
	assert.ok(supervisor.some((entry) => entry.pid === child.pid && entry.startedAt !== ""),
		"spawned selftest supervisor must own its process group");
	groups.set(child.pid, supervisor);
	ownershipEstablished = true;
	const startPath = join(root, "logs", "browser-stage-start.json");
	const descendantPath = join(root, "fake-descendant.pid");
	let start;
	let launched = false;
	for (let attempt = 0; attempt < 200; attempt += 1) {
		try {
			start = JSON.parse(await readFile(startPath, "utf8"));
			await readFile(descendantPath);
			const members = (await processTable()).filter((entry) => entry.processGroupId === start.processGroupId);
			assert.equal(start.childPid, start.processGroupId);
			assert.notEqual(start.processGroupId, child.pid);
			assert.ok(members.some((entry) => entry.pid === start.childPid && entry.parentPid === child.pid));
			groups.set(start.processGroupId, members);
			launched = true;
			break;
		} catch {
			await delay(10);
		}
	}
	assert.equal(
		launched,
		true,
		`${caseName} did not launch its recorded process tree`,
	);
	afterLaunch();
	let workerPids = [];
	let workerTimerPids = [];
	for (let attempt = 0; attempt < 100; attempt += 1) {
		const liveProcesses = await processTable();
		refreshD70GroupWitnesses(groups, liveProcesses);
		workerPids = liveProcesses
			.filter(
				(process) =>
					process.parentPid === child.pid && process.pid !== start.childPid,
			)
			.map((process) => process.pid);
		workerTimerPids = liveProcesses
			.filter((process) => workerPids.includes(process.parentPid))
			.map((process) => process.pid);
		if (workerPids.length >= 2 && workerTimerPids.length >= 2) break;
		await delay(10);
	}
	assert.ok(workerPids.length >= 2, `${caseName} did not expose both stage workers`);
	assert.ok(
		workerTimerPids.length >= 2,
		`${caseName} did not expose both worker timers`,
	);
	const waitForMarker = async (name) => {
		for (let attempt = 0; attempt < 400; attempt += 1) {
			try {
				return await readFile(join(root, name), "utf8");
			} catch {
				await delay(10);
			}
		}
		assert.fail(`${caseName} did not publish ${name}`);
	};
	if (caseName === "precedence-exit-timeout") {
		await writeFile(join(root, "child-release"), "release\n");
		assert.equal((await waitForMarker("winner-observed")).trim(), "exit");
		await writeFile(join(root, "watchdog-release"), "release\n");
		await waitForMarker("watchdog-fired");
		await writeFile(join(root, "supervisor-release"), "release\n");
	} else if (caseName === "precedence-timeout-exit") {
		await writeFile(join(root, "watchdog-release"), "release\n");
		assert.equal((await waitForMarker("winner-observed")).trim(), "timeout");
		await writeFile(join(root, "child-release"), "release\n");
		await waitForMarker("fake-child-exited");
		await writeFile(join(root, "supervisor-release"), "release\n");
	} else if (signal !== null) {
		child.kill(signal);
	}
	const exit = await Promise.race([
		exited,
		delay(timeoutMs, undefined, { ref: false }).then(() => {
			throw new Error(
				`${caseName} shell selftest exceeded ${timeoutMs / 1_000} seconds`,
			);
		}),
	]);
	refreshD70GroupWitnesses(groups, await processTable());
	return {
		durationMs: Date.now() - startedAt,
		exit,
		root,
		stderr,
		stdout,
		workerPids,
		workerTimerPids,
	};
}

async function processExists(pid) {
	if (!Number.isInteger(pid) || pid <= 0) return false;
	return (await processTable()).some((process) => process.pid === pid);
}

test("browser program remains one expression for the Playwright runner", async () => {
	let source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	for (const [marker, replacement] of [
		[
			"__POINTBREAK_BROWSER_DIAGNOSTIC_FAILURE__",
			BrowserDiagnosticFailure.toString(),
		],
		["__POINTBREAK_BROWSER_DIAGNOSTICS__", createBrowserDiagnostics.toString()],
		["__POINTBREAK_CHANGE_BROWSER_CONFIG__", "{}"],
	]) {
		assert.ok(source.includes(marker), `missing browser marker ${marker}`);
		source = source.replace(marker, replacement);
	}

	assert.doesNotThrow(
		() => new Function(`return (${source}\n)`),
		"playwright-cli run-code parses the file as one function expression",
	);
});

test("D80 exact reading routes use Pointbreak canonical query order", async () => {
	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const exactReadingRouteStart = browser.indexOf(
		"const exactReadingRoute = () => {",
	);
	const exactReadingRouteEnd = browser.indexOf(
		"\n\t\t};",
		exactReadingRouteStart,
	);
	const exactReadingRouteSource = browser.slice(
		exactReadingRouteStart,
		exactReadingRouteEnd + 6,
	);
	const canonicalTemplate =
		'return `changes/${encodedChange}/revisions/${encodedRevision}?limit=100&order=change_id_asc&artifactHash=${encodedArtifact}`;';
	const legacyTemplate =
		'return `changes/${encodedChange}/revisions/${encodedRevision}?artifactHash=${encodedArtifact}&limit=100&order=change_id_asc`;';
	const retainedPath =
		"#/changes/change%3Asha256%3Aba077324a8b2a4610ec64df6ffe2e94c87d537bca3afe89d1e37685089501598/revisions/rev%3Asha256%3A7d35aa91c1fb5b6d534cdc41d9b1a36f69e8a5baae88b20420e8dc00084a66ac";
	const retainedArtifact =
		"sha256%3A1295cfa9d8516a15dcaaf8d577589f74976c1344b812ea0a6a16215adce168be";
	const retainedIntended = `${retainedPath}?artifactHash=${retainedArtifact}&limit=100&order=change_id_asc`;
	const canonicalRoute = `${retainedPath}?limit=100&order=change_id_asc&artifactHash=${retainedArtifact}`;
	const routeParts = (value) => {
		const separator = value.indexOf("?");
		return {
			path: separator === -1 ? value : value.slice(0, separator),
			query: Array.from(
				new URLSearchParams(separator === -1 ? "" : value.slice(separator + 1)),
			).sort(([leftKey, leftValue], [rightKey, rightValue]) =>
				leftKey.localeCompare(rightKey) || leftValue.localeCompare(rightValue),
			),
		};
	};
	const lifecycle = await runD70BrowserSelftest(
		async ({ createProfileRequestLifecycle }) => {
			const certify = (acceptedHash) => {
				const page = new FakePage(`http://127.0.0.1:4173/${acceptedHash}`);
				const routeLifecycle = createProfileRequestLifecycle({
					page,
					primaryBaseUrl: "http://127.0.0.1:4173",
				});
				const visit = routeLifecycle.createRouteVisitIntent(canonicalRoute);
				routeLifecycle.activateRouteVisit(visit, { navigationKind: "reload" });
				return routeLifecycle.certifyChangesVisit(visit, acceptedHash);
			};
			return {
				canonical: certify(canonicalRoute),
				legacyOrder: certify(retainedIntended),
				changedValue: certify(
					`${retainedPath}?limit=99&order=change_id_asc&artifactHash=${retainedArtifact}`,
				),
				missingKey: certify(
					`${retainedPath}?limit=100&artifactHash=${retainedArtifact}`,
				),
				addedKey: certify(
					`${canonicalRoute}&q=non-token-negative`,
				),
				duplicateKey: certify(`${canonicalRoute}&limit=100`),
			};
		},
	);

	assert.deepEqual(
		{
			rawBytesDiffer: retainedIntended !== canonicalRoute,
			pathMatches: routeParts(retainedIntended).path === routeParts(canonicalRoute).path,
			queryMultisetMatches:
				JSON.stringify(routeParts(retainedIntended).query) ===
				JSON.stringify(routeParts(canonicalRoute).query),
			canonicalTemplateCount:
				exactReadingRouteSource.split(canonicalTemplate).length - 1,
			legacyTemplateCount:
				exactReadingRouteSource.split(legacyTemplate).length - 1,
			lifecycle,
		},
		{
			rawBytesDiffer: true,
			pathMatches: true,
			queryMultisetMatches: true,
			canonicalTemplateCount: 1,
			legacyTemplateCount: 0,
			lifecycle: {
				canonical: true,
				legacyOrder: false,
				changedValue: false,
				missingKey: false,
				addedKey: false,
				duplicateKey: false,
			},
		},
	);
});

test("shakedown mode owns its root and exits after one shared representative case", async () => {
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const readme = await readFile(
		new URL("./README.md", import.meta.url),
		"utf8",
	);

	assert.match(shell, /--shakedown\) mode="shakedown"; shift ;;/);
	assert.match(
		shell,
		/shakedown_root="\$\(mktemp -d "\$shakedown_parent\/pointbreak-change-inspector-shakedown\.XXXXXX"\)"/,
	);
	assert.match(shell, /cleanup_shakedown_root/);
	assert.match(shell, /--arg mode "\$mode"/);
	assert.match(shell, /mode: \$mode/);
	assert.equal(
		(shell.match(/run_pw run-code --filename=/g) ?? []).length,
		1,
		"both modes must use the same browser runner",
	);

	const materialize = shell.indexOf('"$matrix_materializer" "$fixture_repo"');
	const modeSplit = shell.indexOf('if [ "$mode" = "full" ]; then', materialize);
	const primaryServer = shell.indexOf(
		'"$pointbreak_binary" inspect --repo "$fixture_repo"',
		modeSplit,
	);
	const browserRun = shell.indexOf(
		"run_pw run-code --filename=",
		primaryServer,
	);
	assert.ok(
		materialize >= 0 &&
			modeSplit > materialize &&
			primaryServer > modeSplit &&
			browserRun > primaryServer,
		"shakedown must share materialization, primary server, and browser launch paths",
	);

	const shakedown = browser.indexOf('if (config.mode === "shakedown")');
	const fullMatrix = browser.indexOf(
		'await diagnostics.section("Reader readiness"',
	);
	assert.ok(
		shakedown >= 0 && fullMatrix > shakedown,
		"the shakedown branch must precede the full matrix",
	);
	const branch = browser.slice(shakedown, fullMatrix);
	assert.equal(
		(
			branch.match(
				/diagnostics\.section\("Shakedown exact reading and quiet polling"/g,
			) ?? []
		).length,
		1,
		"shakedown must run exactly one named representative section",
	);
	assert.match(branch, /data-browser-poll-sentinel/);
	assert.match(branch, /\/api\/v2\/profile/);
	assert.match(branch, /profileCompletions/);
	assert.match(branch, /return shakedownResult/);
	assert.match(readme, /--shakedown/);
});

test("D73 base shakedown repeats its exact-detail open without widening the harness", async () => {
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const readme = await readFile(
		new URL("./README.md", import.meta.url),
		"utf8",
	);
	const canonicalShell = shell
		.replace(
			/\n\s*# POINTBREAK_D78_PROOF_VALIDATION_BEGIN[\s\S]*?\n\s*# POINTBREAK_D78_PROOF_VALIDATION_END\n/,
			"\n",
		)
		.replace(
			/\n\s*# POINTBREAK_D78_PROOF_COPY_BEGIN[\s\S]*?\n\s*# POINTBREAK_D78_PROOF_COPY_END\n/,
			"\n",
		);
	assert.equal(
		createHash("sha256").update(canonicalShell).digest("hex"),
		"1a81c3355f6aa326d41eda58b30f80d559d211eaf6c3ec6ce017127cd965f552",
		"heartbeat deadline and failure-retention shell outside D78 proof plumbing must remain byte-pinned",
	);
	const browserDocumentation = readme
		.split(/(?=^## )/m)
		.find((section) => section.startsWith("## Review examples and browser evidence\n"));
	assert.ok(browserDocumentation, "browser evidence documentation section is missing");
	assert.equal(
		createHash("sha256").update(browserDocumentation).digest("hex"),
		"02d0b06873a3a0dd4aac74ac160eb3a80db4cd2a82bcde5286cb910fb015251e",
		"the current shakedown contract documentation must remain byte-pinned",
	);

	const branchStart = browser.indexOf('if (config.mode === "shakedown")');
	const fullMatrix = browser.indexOf(
		'await diagnostics.section("Reader readiness"',
	);
	assert.ok(branchStart >= 0 && fullMatrix > branchStart);
	const branch = browser.slice(branchStart, fullMatrix);
	const approvedReloadOpen =
		'\t\t\t\tawait open(\n' +
		'\t\t\t\t\texactReadingRoute(),\n' +
		'\t\t\t\t\tlayouts[1],\n' +
		'\t\t\t\t\t"shakedown exact reading reload",\n' +
		'\t\t\t\t);\n';
	const approvedSetupAndRun =
		'\t\t\tsetup: () =>\n' +
		'\t\t\t\topen(\n' +
		'\t\t\t\t\texactReadingRoute(),\n' +
		'\t\t\t\t\tlayouts[1],\n' +
		'\t\t\t\t\t"shakedown exact reading setup",\n' +
		'\t\t\t\t),\n' +
		'\t\t\trun: async () => {\n' +
		approvedReloadOpen;
	// Reconstruct only the removed contradictory assertion; every other base byte stays pinned.
	const oldRawAssertion = [
		'expect(', 'requestFailures.length === 0,', '"shakedown browser requests",',
		'JSON.stringify(requestFailures),', '{ expected: [], actual: requestFailures },', ');',
	].map((line, index) => "\t\t\t\t" + (index > 0 && index < 5 ? "\t" : "") + line + "\n").join("");
	assert.equal(branch.includes('requestFailures.length === 0'), false);
	const canonicalBranch = branch.replace('\t\t\t\tawait screenshot("shakedown-exact-reading");', oldRawAssertion + '\t\t\t\tawait screenshot("shakedown-exact-reading");')
		.replace(
			/\n\s*\/\/ POINTBREAK_D78_BASE_SETUP_PLUMBING_BEGIN\n\s*let repairBaseSetupOpen[\s\S]*?\n\s*\/\/ POINTBREAK_D78_BASE_SETUP_PLUMBING_END\n/,
			"\n",
		)
		.replace(
			/\n\s*\/\/ POINTBREAK_D78_BASE_SETUP_PLUMBING_BEGIN\n\s*setup: async[\s\S]*?\n\s*\/\/ POINTBREAK_D78_BASE_SETUP_PLUMBING_END\n/,
			`\n${approvedSetupAndRun}`,
		)
		.replace(
			/\n\s*\/\/ POINTBREAK_D78_BASE_PROOF_BEGIN[\s\S]*?\n\s*\/\/ POINTBREAK_D78_BASE_PROOF_END\n/,
			"\n",
		)
		.replace(
			/\n\s*\/\/ POINTBREAK_D78_BASE_PROOF_ATTACHMENT_BEGIN[\s\S]*?\n\s*\/\/ POINTBREAK_D78_BASE_PROOF_ATTACHMENT_END\n/,
			"\n",
		);
	assert.equal(
		canonicalBranch.split(approvedReloadOpen).length - 1,
		1,
		"the existing base section must contain exactly one approved reload statement",
	);
	assert.equal(
		createHash("sha256")
			.update(canonicalBranch.replace(approvedReloadOpen, ""))
			.digest("hex"),
		"09acdda0a52b5c33a95d5b559d6fb327e7b475185d6d78cb8fb6e3e3cb0b42e0",
		"D73 must not change any other base-shakedown byte",
	);
	const sectionStart = canonicalBranch.indexOf(
		'diagnostics.section("Shakedown exact reading and quiet polling"',
	);
	const resultStart = canonicalBranch.indexOf(
		"recordCurrentFocusedRequestHealth();",
		sectionStart,
	);
	assert.ok(sectionStart >= 0 && resultStart > sectionStart);
	const section = canonicalBranch.slice(sectionStart, resultStart);
	assert.equal(
		(section.match(/open\(\s*exactReadingRoute\(\)/g) ?? []).length,
		2,
		"the existing section must own one setup open and one exact-detail reload open",
	);
	const runStart = section.indexOf("run: async () => {");
	const reloadOpen = section.indexOf(
		'"shakedown exact reading reload"',
		runStart,
	);
	const firstExistingAssertion = section.indexOf(
		'const detailText = await page.locator("#detail-body").innerText();',
		runStart,
	);
	assert.ok(
		runStart >= 0 &&
			reloadOpen > runStart &&
			firstExistingAssertion > reloadOpen,
		"the repeated production open must be the first operation in the retained run body",
	);
	assert.equal(
		(section.match(/await screenshot\("shakedown-exact-reading"\)/g) ?? [])
			.length,
		1,
		"the repaired section must retain exactly one existing screenshot",
	);
});

test("single-journey focused shakedowns are literal, root-owned, and exit before the full matrix", async () => {
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const readme = await readFile(
		new URL("./README.md", import.meta.url),
		"utf8",
	);
	const modes = [
		{
			flag: "--shakedown-timeline-boundary",
			mode: "shakedown-timeline-boundary",
			section: "Shakedown Timeline boundary and quiet polling",
		},
		{
			flag: "--shakedown-exact-history-focus",
			mode: "shakedown-exact-history-focus",
			section: "Shakedown exact history and focus",
		},
	];

	for (const { flag, mode, section } of modes) {
		assert.match(
			shell,
			new RegExp(`${flag.replaceAll("-", "\\-")}\\) mode="${mode}"; shift ;;`),
			`${flag} must have one explicit parser arm`,
		);
		assert.match(readme, new RegExp(flag.replaceAll("-", "\\-")));
		const branchStart = browser.indexOf(`if (config.mode === "${mode}")`);
		const fullMatrix = browser.indexOf(
			'await diagnostics.section("Reader readiness"',
		);
		assert.ok(
			branchStart >= 0 && branchStart < fullMatrix,
			`${mode} must branch before the full matrix`,
		);
		const branch = browser.slice(branchStart, fullMatrix);
		assert.equal(
			(
				branch.match(
					new RegExp(`diagnostics\\.section\\(\\s*"${section}"`, "g"),
				) ?? []
			).length,
			1,
			`${mode} must run exactly one named journey`,
		);
		assert.match(branch, /return focusedShakedownResult/);
	}

	assert.match(
		shell,
		/case "\$mode" in[\s\S]*shakedown\|shakedown-timeline-boundary\|shakedown-exact-history-focus\|shakedown-return-destinations\)/,
		"all four shakedowns must share the self-owned root path",
	);
	assert.match(
		shell,
		/creates its own root and cannot use --root/,
		"a caller root must be rejected for every shakedown",
	);
	assert.doesNotMatch(
		shell,
		/--(?:section|shakedown-section|mode)[= )]/,
		"the harness must not expose a generic section or mode selector",
	);
	assert.match(
		browser,
		/config\.mode !== "full"[\s\S]*config\.mode !== "shakedown"[\s\S]*config\.mode !== "shakedown-timeline-boundary"[\s\S]*config\.mode !== "shakedown-exact-history-focus"[\s\S]*config\.mode !== "shakedown-return-destinations"/,
		"the browser program must reject every mode outside the closed set",
	);
	assert.doesNotMatch(
		browser,
		/new URL\(/,
		"focused modes must remain executable in the Playwright run-code sandbox",
	);
});

test("exact-history shakedown selects the primary Revision resource action", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const branchStart = source.indexOf(
		'if (config.mode === "shakedown-exact-history-focus")',
	);
	const fullMatrix = source.indexOf(
		'await diagnostics.section("Reader readiness"',
		branchStart,
	);
	assert.ok(
		branchStart >= 0 && fullMatrix > branchStart,
		"missing exact-history shakedown branch",
	);
	const branch = source.slice(branchStart, fullMatrix);
	assert.match(
		branch,
		/page\s*\.locator\("#detail-body > \.detail-actions"\)\s*\.getByRole\("button", \{[\s\S]*name: "Open authoritative captured diff",[\s\S]*exact: true,[\s\S]*\}\)/,
		"the journey must distinguish the primary Revision action from association-card actions",
	);
	assert.doesNotMatch(
		branch,
		/const resourceAction = page\.getByRole\(/,
		"the exact-history journey must not count same-named actions across the full page",
	);
});

test("Changes G waits for the terminal destination route, page key, and selected card", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const helperStart = source.indexOf(
		"const waitForChangesTerminalDestination =",
	);
	const sectionStart = source.indexOf(
		'await diagnostics.section("Changes keyboard and filters"',
	);
	const sectionEnd = source.indexOf(
		'await diagnostics.section("Change topology cards"',
		sectionStart,
	);
	assert.notEqual(helperStart, -1, "missing Changes terminal destination wait");
	assert.ok(sectionStart >= 0 && sectionEnd > sectionStart);
	const helper = source.slice(
		helperStart,
		source.indexOf("\n\tconst ", helperStart + 1),
	);
	assert.match(helper, /data-change-page=["']last["']/);
	assert.match(helper, /data-change-target-route/);
	assert.match(helper, /page\.keyboard\.press\("G"\)/);
	assert.match(
		helper,
		/location\.hash !== expectedHash/,
		"the wait must reject every route except the terminal destination",
	);
	assert.match(
		helper,
		/dataset\.changeListKey[\s\S]*JSON\.parse\(rawKey\)/,
		"the wait must bind the painted page key",
	);
	assert.match(
		helper,
		/change-card-selected[\s\S]*unit-card\[data-change-id\][\s\S]*key\.changes\.at\(-1\)/,
		"the destination wait must require its terminal card to be selected",
	);
	const section = source.slice(sectionStart, sectionEnd);
	assert.match(
		section,
		/const changesTraversal = await traverseChangesTerminalAndFirst\(\);[\s\S]*"G boundary"[\s\S]*"g boundary"/,
		"the full Changes journey must await the shared terminal and first-page destinations",
	);
});

test("D69 preserves the 16 unrelated full sections, scale producer, and reduced-motion D68 body", async () => {
	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const fullSectionNames = [
		"Reader readiness",
		"Derived recovery and fallback",
		"Timeline overview and chronology",
		"Timeline search and correlation",
		"Timeline preferences",
		"Timeline keyboard and exact detail",
		"Timeline follow and stale continuation",
		"Changes and Attention paging",
		"Attention guidance",
		"Changes keyboard and filters",
		"Change topology cards",
		"Change relationship graph",
		"Exact Revision selection and history",
		"Shared Revision membership",
		"Split, preferences, and dialogs",
		"Fact relationship graph",
		"Annotated diff",
		"Exact detail and reading",
		"Exact resource availability",
		"Polling retention and reduced motion",
		"Browser runtime",
	];
	const frozenSectionNames = fullSectionNames.filter(
		(name) =>
			name !== "Derived recovery and fallback" &&
			name !== "Timeline keyboard and exact detail" &&
			name !== "Changes keyboard and filters" &&
			name !== "Polling retention and reduced motion" &&
			name !== "Browser runtime",
	);
	const observedFullSectionNames = [
		...browser.matchAll(/^\tawait diagnostics\.section\("([^"]+)"/gm),
	]
		.map((match) => match[1])
		.slice(-fullSectionNames.length);
	assert.deepEqual(
		observedFullSectionNames,
		fullSectionNames,
		"the complete D68 full-section ledger must remain explicit",
	);
	assert.equal(frozenSectionNames.length, 16);

	const sectionSource = (name) => {
		const start = browser.indexOf(`\tawait diagnostics.section("${name}"`);
		assert.notEqual(start, -1, `missing full section ${name}`);
		const next = browser.indexOf(
			'\n\tawait diagnostics.section("',
			start + 1,
		);
		assert.notEqual(next, -1, `missing boundary after full section ${name}`);
		let content = browser.slice(start, next + 1);
		// Keep the historical floor; normalize only the approved pixel comparisons.
		for (const [current, original] of [["isMeasuredGraphCanvas(narrowChangeGraphGeometry),", "narrowChangeGraphGeometry.clientWidth > 0 &&\n\t\t\t\t\tnarrowChangeGraphGeometry.scrollWidth >=\n\t\t\t\t\t\tnarrowChangeGraphGeometry.clientWidth &&\n\t\t\t\t\tnarrowChangeGraphGeometry.svgWidth > 0 &&\n\t\t\t\t\tnarrowChangeGraphGeometry.scrollWidth >=\n\t\t\t\t\t\tnarrowChangeGraphGeometry.svgWidth,"], ["isMeasuredGraphEnd(narrowChangeGraphGeometry, changeGraphEnd, changeGraphHome)", "changeGraphEnd === changeGraphMaxScroll && changeGraphHome === 0"], ["isMeasuredGraphEnd(narrowGraphGeometry, graphEnd, graphHome)", "graphEnd ===\n\t\t\t\t\tnarrowGraphGeometry.scrollWidth - narrowGraphGeometry.clientWidth &&\n\t\t\t\t\tgraphHome === 0"], ["scrollWidth: \">= clientWidth and within 1 CSS px of intrinsic svgWidth\"", "scrollWidth: \">= clientWidth and >= svgWidth\""]]) content = content.replace(current, original);
		return content.replace("\t\t\tawait page.keyboard.press(\"3\");\n\t\t\t// A history URL changes before its profile and destination have hydrated.\n\t\t\tconst attentionReady = await page.waitForFunction(() => {\n\t\t\t\tconst master = document.querySelector(\"#master\");\n\t\t\t\tconst refusal = master?.textContent?.trim();\n\t\t\t\tif (refusal?.startsWith(\"Reader refused:\")) return { state: \"refused\", detail: refusal };\n\t\t\t\tif (!location.hash.startsWith(\"#/attention?\") || !document.querySelector(\"#master h1\")) return false;\n\t\t\t\ttry { return JSON.parse(master?.dataset.changeListKey ?? \"null\")?.lens === \"attention\" ? { state: \"ready\" } : false; }\n\t\t\t\tcatch { return false; }\n\t\t\t});\n\t\t\tconst attentionReadiness = await attentionReady.jsonValue();\n\t\t\tawait attentionReady.dispose();\n\t\t\tif (attentionReadiness.state === \"refused\") fail(\"exact history Attention destination\", attentionReadiness.detail);\n\t\t\tawait page.goBack();\n\t\t\tconst historyRevisionReady = await page.waitForFunction(\n\t\t\t\tisAcceptedExactReadingInPage,\n\t\t\t\t{ expectedHash: revisionHash, expectedRoute: revisionRoute },\n\t\t\t);\n\t\t\tconst historyRevisionReadiness = await historyRevisionReady.jsonValue();\n\t\t\tawait historyRevisionReady.dispose();\n\t\t\tif (historyRevisionReadiness.state === \"refused\") fail(\"exact history Revision destination\", historyRevisionReadiness.detail);\n\t\t\tawait page.keyboard.press(\"Escape\");\n\t\t\tawait page.waitForFunction(() => location.hash.startsWith(\"#/changes?\"));\n", "\t\t\tawait page.keyboard.press(\"3\");\n\t\t\tawait page.waitForFunction(() =>\n\t\t\t\tlocation.hash.startsWith(\"#/attention?\"),\n\t\t\t);\n\t\t\tawait page.goBack();\n\t\t\tawait page.waitForFunction(() => location.hash.includes(\"/revisions/\"));\n\t\t\tawait page.keyboard.press(\"Escape\");\n\t\t\tawait page.waitForFunction(() => location.hash.startsWith(\"#/changes?\"));\n");
	};
	const preservation = createHash("sha256");
	for (const name of frozenSectionNames) {
		const source = sectionSource(name);
		preservation.update(
			`section\0${name}\0${Buffer.byteLength(source)}\0`,
		);
		preservation.update(source);
	}
	const scaleStartMarker =
		'if [ "$mode" = "full" ]; then\nprintf \'pub const BROWSER_SCALE: u32 = 0;\\n\' >"$fixture_repo/src/browser-scale.rs"';
	const scaleStart = shell.indexOf(scaleStartMarker);
	const scaleEnd = shell.indexOf(
		"\n# An initial Change capture mints",
		scaleStart,
	);
	assert.ok(
		scaleStart >= 0 && scaleEnd > scaleStart,
		"missing exact full scale-producer slice",
	);
	const scaleSource = shell.slice(scaleStart, scaleEnd);
	preservation.update(
		`shell\0full-scale-producer\0${Buffer.byteLength(scaleSource)}\0`,
	);
	preservation.update(scaleSource);
	assert.equal(
		preservation.digest("hex"),
		"1ab864c6411374b848a4347099eb7f54b507512d49ec56fb45a30c3c52989083",
		"16 unrelated passing full sections and the complete scale producer changed from D68",
	);

	const reducedStart = browser.indexOf(
		'\tawait diagnostics.section("Polling retention and reduced motion"',
	);
	const reducedEnd = browser.indexOf(
		"\n\tawait settleResponseInspections();",
		reducedStart,
	);
	assert.ok(
		reducedStart >= 0 && reducedEnd > reducedStart,
		"missing complete reduced-motion section boundary",
	);
	const reducedSource = browser.slice(reducedStart, reducedEnd);
	const optionalArmLiteral =
		'\t\t\t\t{ profileSupersessionArm: "optional" },\n';
	const armOccurrences = reducedSource.split(optionalArmLiteral).length - 1;
	assert.ok(
		armOccurrences === 0 || armOccurrences === 1,
		"reduced-motion may contain at most the one exact optional arm literal",
	);
	const canonicalReducedSource = reducedSource.replace(optionalArmLiteral, "");
	assert.equal(
		createHash("sha256").update(canonicalReducedSource).digest("hex"),
		"57532687ce2b0b6009a0ded69a3b739f4e42b41fadf861d052409d6393f93b67",
		"reduced-motion differs from D68 beyond its one exact optional arm literal",
	);
});

test("D69 shares one semantic Changes terminal-to-first journey across focused and full paths", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const firstStart = source.indexOf("const waitForChangesFirstDestination =");
	assert.notEqual(firstStart, -1, "missing Changes first-page destination wait");
	const firstEnd = source.indexOf("\n\tconst ", firstStart + 1);
	const firstHelper = source.slice(firstStart, firstEnd);
	assert.match(firstHelper, /location\.hash !== expectedHash/);
	assert.match(
		firstHelper,
		/dataset\.changeListKey[\s\S]*JSON\.parse\(rawKey\)/,
		"the first-page wait must bind the painted list key",
	);
	assert.match(
		firstHelper,
		/JSON\.stringify\(keyQuery\) === JSON\.stringify\(expectedQuery\)/,
		"the first-page wait must bind the exact rendered query",
	);
	assert.match(
		firstHelper,
		/change-card-selected[\s\S]*cards\[0\][\s\S]*key\.changes\[0\]/,
		"the first-page wait must require the first keyed card to be selected",
	);

	const journeyStart = source.indexOf(
		"const traverseChangesTerminalAndFirst =",
	);
	assert.notEqual(journeyStart, -1, "missing shared Changes G-to-g journey");
	const journeyEnd = source.indexOf("\n\tconst ", journeyStart + 1);
	const journey = source.slice(journeyStart, journeyEnd);
	assert.match(
		journey,
		/await waitForChangesTerminalDestination\(\)[\s\S]*page\.keyboard\.press\("g"\)[\s\S]*waitForChangesFirstDestination\(/,
	);

	const focusedStart = source.indexOf(
		'await diagnostics.section("Shakedown Changes terminal return"',
	);
	const focusedEnd = source.indexOf(
		'await diagnostics.section("Shakedown parallel-current exact history"',
		focusedStart,
	);
	const fullStart = source.indexOf(
		'await diagnostics.section("Changes keyboard and filters"',
	);
	const fullEnd = source.indexOf(
		'await diagnostics.section("Change topology cards"',
		fullStart,
	);
	for (const [label, section] of [
		["focused", source.slice(focusedStart, focusedEnd)],
		["full", source.slice(fullStart, fullEnd)],
	]) {
		assert.equal(
			(section.match(/traverseChangesTerminalAndFirst\(/g) ?? []).length,
			1,
			`${label} Changes must call the shared G-to-g journey exactly once`,
		);
	}
});

test("D69 profile supersession accounting is exact-object, explicit-arm, and fail-closed", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const classifierStart = source.indexOf(
		"function isAdmissibleProfileSupersessionFailure(",
	);
	assert.notEqual(
		classifierStart,
		-1,
		"missing pure profile-supersession classifier",
	);
	const classifierEnd = source.indexOf("\n\tconst ", classifierStart);
	const classify = new Function(
		`${source.slice(classifierStart, classifierEnd)}\nreturn isAdmissibleProfileSupersessionFailure;`,
	)();
	const request = {};
	const transition = {
		arm: "optional",
		sourceHash: "#/changes?limit=100&order=change_id_asc",
		targetHash: "#/timeline?limit=100&order=desc",
		profileRequestsBeforeNavigation: [request],
		destinationSucceeded: true,
	};
	const record = {
		request,
		transition,
		method: "GET",
		resourceType: "fetch",
		url: "http://127.0.0.1:4173/api/v2/profile",
		error: "net::ERR_ABORTED",
	};
	assert.equal(
		classify(record, "http://127.0.0.1:4173"),
		true,
		"the exact successful pre-navigation profile supersession must be admissible",
	);
	for (const [label, candidate] of [
		["unarmed", { ...record, transition: { ...transition, arm: null } }],
		["new request", { ...record, request: {} }],
		["wrong method", { ...record, method: "POST" }],
		["wrong resource", { ...record, resourceType: "document" }],
		["wrong origin", { ...record, url: "http://127.0.0.1:4174/api/v2/profile" }],
		["wrong endpoint", { ...record, url: "http://127.0.0.1:4173/api/v2/changes" }],
		["wrong error", { ...record, error: "net::ERR_FAILED" }],
		[
			"multiple profile requests",
			{
				...record,
				transition: {
					...transition,
					profileRequestsBeforeNavigation: [request, {}],
				},
			},
		],
		[
			"unsuccessful destination",
			{
				...record,
				transition: { ...transition, destinationSucceeded: false },
			},
		],
		[
			"wrong source lens",
			{
				...record,
				transition: { ...transition, sourceHash: "#/attention" },
			},
		],
		[
			"wrong destination lens",
			{
				...record,
				transition: { ...transition, targetHash: "#/attention" },
			},
		],
	]) {
		assert.equal(
			classify(candidate, "http://127.0.0.1:4173"),
			false,
			`${label} must remain fatal`,
		);
	}

	assert.match(source, /function createProfileRequestLifecycle\(/);
	assert.match(source, /page\.on\("request", requestStarted\)/);
	assert.match(
		source,
		/page\.on\("response",[\s\S]*requestTerminated\(response\.request\(\), "response"\)/,
	);
	assert.match(
		source,
		/page\.on\("requestfinished",[\s\S]*requestTerminated\(request, "requestfinished"\)/,
	);
	assert.match(
		source,
		/page\.on\("requestfailed",[\s\S]*requestTerminated\(request, "requestfailed"\)/,
	);
	assert.match(
		source,
		/profileRequestsBeforeNavigation[\s\S]*page\.goto\(targetUrl/,
		"the exact Request-object snapshot must precede navigation",
	);
	assert.equal(
		(source.match(/\{ profileSupersessionArm: "optional" \}/g) ?? []).length,
		1,
		"full reduced-motion must own exactly one optional arm argument",
	);
	assert.equal(
		(source.match(/\{ profileSupersessionArm: "required" \}/g) ?? []).length,
		1,
		"the fourth focused section must own exactly one required arm argument",
	);
	assert.match(
		source,
		/admissibleProfileSupersessionFailures\.length <= 1/,
		"the whole invocation may admit at most one exact supersession failure",
	);
});

test("D70 production lifecycle binds committed documents and exact accepted route visits", async () => {
	const result = await runD70BrowserSelftest(
		async ({ createProfileRequestLifecycle, settlementTimeoutMs }) => {
			assert.equal(settlementTimeoutMs, 30_000);
			const page = new FakePage(
				"http://127.0.0.1:4173/#/?token=bootstrap-secret",
			);
			const timers = new ManualTimers();
			const lifecycleFailures = [];
			const requestFailures = [];
			const lifecycle = createProfileRequestLifecycle({
				page,
				primaryBaseUrl: "http://127.0.0.1:4173",
				now: () => timers.now,
				setTimer: timers.setTimeout,
				clearTimer: timers.clearTimeout,
				onLifecycleFailure: (failure) => lifecycleFailures.push(failure),
				onRequestFailure: (failure) => requestFailures.push(failure),
			});

			const staleBootstrap = new FakeRequest({ frame: page.mainFrame() });
			page.emit("request", staleBootstrap);
			assert.equal(
				lifecycle.requestRecord(staleBootstrap).sourceHash,
				"#/",
				"request-start ownership must not retain the bootstrap capability",
			);
			const navigationRoot = new FakeRequest({
				frame: page.mainFrame(),
				navigation: true,
				resourceType: "document",
				url: "http://127.0.0.1:4173/redirect-one",
			});
			const navigationRedirect = new FakeRequest({
				frame: page.mainFrame(),
				navigation: true,
				resourceType: "document",
				redirectedFrom: navigationRoot,
				url: "http://127.0.0.1:4173/redirect-two",
			});
			const navigationFinal = new FakeRequest({
				frame: page.mainFrame(),
				navigation: true,
				resourceType: "document",
				redirectedFrom: navigationRedirect,
				url: "http://127.0.0.1:4173/",
			});
			for (const request of [
				navigationRoot,
				navigationRedirect,
				navigationFinal,
			]) {
				page.emit("request", request);
				page.emit("response", new FakeResponse(request));
				page.emit("requestfinished", request);
				assert.equal(lifecycle.state().committedDocumentGeneration, 0);
				assert.equal(
					lifecycle.state().pendingNavigationRoot,
					navigationRoot,
					"successful Request settlement must not erase the redirect-root token",
				);
			}
			page.setUrl(
				"http://127.0.0.1:4173/#/changes?limit=100&order=change_id_asc",
			);
			page.emit("domcontentloaded");
			assert.equal(lifecycle.state().committedDocumentGeneration, 1);
			assert.equal(lifecycle.state().pendingNavigationRoot, null);
			assert.equal(lifecycle.requestRecord(staleBootstrap).status, "retired");
			page.emit("domcontentloaded");
			assert.equal(
				lifecycle.state().committedDocumentGeneration,
				1,
				"a DCL without a pending redirect root must not advance generation",
			);
			page.emit("requestfailed", staleBootstrap);
			assert.equal(requestFailures.at(-1).transition, null);
			assert.equal(requestFailures.at(-1).retired, true);

			const acceptedVisit = lifecycle.createRouteVisitIntent(
				"#/changes?limit=100&order=change_id_asc",
			);
			lifecycle.activateRouteVisit(acceptedVisit);
			const currentPoll = new FakeRequest({ frame: page.mainFrame() });
			page.emit("request", currentPoll);
			assert.equal(
				lifecycle.requestRecord(currentPoll).routeVisitId,
				acceptedVisit.id,
				"a poll begun after route intent but before readiness must retain the visit",
			);
			assert.equal(
				lifecycle.certifyChangesVisit(acceptedVisit, acceptedVisit.intendedHash),
				true,
			);
			assert.deepEqual(lifecycle.eligibleProfileRequests(acceptedVisit), [
				currentPoll,
			]);
			assert.equal(
				await lifecycle.awaitRequiredProfileRequest(acceptedVisit),
				currentPoll,
				"the required arm must reuse an already-outstanding eligible poll",
			);
			const arm = lifecycle.snapshotProfileArm({
				arm: "optional",
				targetHash: "#/timeline?limit=100&order=desc",
			});
			assert.deepEqual(arm.candidates, [currentPoll]);
			assert.equal(lifecycle.state().currentRouteVisit, null);
			assert.deepEqual(
				lifecycle.eligibleProfileRequests(acceptedVisit),
				[],
				"a consumed visit must stay closed after the outgoing arm",
			);
			assert.ok(
				lifecycle.requestRecord(currentPoll).ordinal >
					lifecycle.requestRecord(staleBootstrap).ordinal,
				"request ordinals must be monotonic and invocation-local",
			);
			assert.equal(lifecycle.requestRecord(currentPoll).documentGeneration, 1);
			assert.equal(lifecycle.requestRecord(currentPoll).initiator, "main-frame");

			const sameHashVisit = lifecycle.createRouteVisitIntent(
				acceptedVisit.intendedHash,
			);
			lifecycle.activateRouteVisit(sameHashVisit);
			assert.equal(
				lifecycle.certifyChangesVisit(sameHashVisit, sameHashVisit.intendedHash),
				true,
			);
			assert.deepEqual(
				lifecycle.eligibleProfileRequests(sameHashVisit),
				[],
				"an earlier identical-hash visit must not regain ownership",
			);
			const generationBeforeSameDocumentRoute =
				lifecycle.state().committedDocumentGeneration;
			page.emit("framenavigated", page.mainFrame());
			assert.equal(
				lifecycle.state().currentRouteVisit,
				null,
				"an unowned main-frame route event must invalidate even an identical hash",
			);
			assert.equal(
				lifecycle.state().committedDocumentGeneration,
				generationBeforeSameDocumentRoute,
				"a same-document route event must not advance document generation",
			);

			const acceptedLifecycle = ({
				url = "http://127.0.0.1:4173/#/changes?limit=100&order=change_id_asc",
			} = {}) => {
				const candidatePage = new FakePage(url);
				const candidateFailures = [];
				const candidateLifecycle = createProfileRequestLifecycle({
					page: candidatePage,
					primaryBaseUrl: "http://127.0.0.1:4173",
					now: () => timers.now,
					setTimer: timers.setTimeout,
					clearTimer: timers.clearTimeout,
					onLifecycleFailure: (failure) =>
						candidateFailures.push(failure),
					onRequestFailure: () => {},
				});
				const candidateVisit = candidateLifecycle.createRouteVisitIntent(
					"#/changes?limit=100&order=change_id_asc",
				);
				candidateLifecycle.activateRouteVisit(candidateVisit);
				return {
					failures: candidateFailures,
					lifecycle: candidateLifecycle,
					page: candidatePage,
					visit: candidateVisit,
				};
			};

			const zero = acceptedLifecycle();
			assert.equal(
				zero.lifecycle.certifyChangesVisit(
					zero.visit,
					zero.visit.intendedHash,
				),
				true,
			);
			const zeroArm = zero.lifecycle.snapshotProfileArm({
				arm: "optional",
				targetHash: "#/timeline?limit=100&order=desc",
			});
			assert.deepEqual(zeroArm.candidates, []);
			assert.equal(zeroArm.transition, null);
			assert.equal(zero.lifecycle.currentAcceptedRouteVisit(), null);

			const future = acceptedLifecycle();
			assert.equal(
				future.lifecycle.certifyChangesVisit(
					future.visit,
					future.visit.intendedHash,
				),
				true,
			);
			const futureRequired = future.lifecycle.awaitRequiredProfileRequest(
				future.visit,
			);
			const futurePoll = new FakeRequest({ frame: future.page.mainFrame() });
			future.page.emit("request", futurePoll);
			assert.equal(await futureRequired, futurePoll);

			const completedFuture = acceptedLifecycle();
			assert.equal(
				completedFuture.lifecycle.certifyChangesVisit(
					completedFuture.visit,
					completedFuture.visit.intendedHash,
				),
				true,
			);
			const completedRequired =
				completedFuture.lifecycle.awaitRequiredProfileRequest(
					completedFuture.visit,
				);
			const completedFuturePoll = new FakeRequest({
				frame: completedFuture.page.mainFrame(),
			});
			completedFuture.page.emit("request", completedFuturePoll);
			completedFuture.page.emit(
				"response",
				new FakeResponse(completedFuturePoll),
			);
			assert.equal(await completedRequired, completedFuturePoll);
			const completedRequiredArm =
				completedFuture.lifecycle.snapshotProfileArm({
					arm: "required",
					targetHash: "#/timeline?limit=100&order=desc",
				});
			assert.deepEqual(completedRequiredArm.candidates, []);
			assert.equal(completedRequiredArm.transition, null);
			assert.equal(
				completedFuture.lifecycle.currentAcceptedRouteVisit(),
				completedFuture.visit,
				"a completed required poll must retain the accepted source visit for retry",
			);

			const multiple = acceptedLifecycle();
			const firstConcurrent = new FakeRequest({
				frame: multiple.page.mainFrame(),
			});
			const secondConcurrent = new FakeRequest({
				frame: multiple.page.mainFrame(),
			});
			multiple.page.emit("request", firstConcurrent);
			multiple.page.emit("request", secondConcurrent);
			assert.equal(
				multiple.lifecycle.certifyChangesVisit(
					multiple.visit,
					multiple.visit.intendedHash,
				),
				true,
			);
			assert.equal(
				await multiple.lifecycle.awaitRequiredProfileRequest(multiple.visit),
				firstConcurrent,
				"the subsequent snapshot, not the wait helper, owns multiple-candidate refusal",
			);
			const multipleArm = multiple.lifecycle.snapshotProfileArm({
				arm: "optional",
				targetHash: "#/timeline?limit=100&order=desc",
			});
			assert.deepEqual(multipleArm.candidates, [
				firstConcurrent,
				secondConcurrent,
			]);
			assert.equal(multipleArm.transition, null);
			assert.equal(multiple.lifecycle.currentAcceptedRouteVisit(), null);

			const ineligible = acceptedLifecycle();
			const completed = new FakeRequest({ frame: ineligible.page.mainFrame() });
			for (const request of [
				new FakeRequest({ frame: new FakeFrame(() => "about:blank") }),
				new FakeRequest({ frameUnavailable: true }),
				new FakeRequest({ frame: ineligible.page.mainFrame(), method: "POST" }),
				new FakeRequest({
					frame: ineligible.page.mainFrame(),
					resourceType: "document",
				}),
				new FakeRequest({
					frame: ineligible.page.mainFrame(),
					url: "http://127.0.0.1:4173/api/v2/history",
				}),
				completed,
			]) {
				ineligible.page.emit("request", request);
			}
			ineligible.page.emit("response", new FakeResponse(completed));
			assert.equal(
				ineligible.lifecycle.certifyChangesVisit(
					ineligible.visit,
					ineligible.visit.intendedHash,
				),
				true,
			);
			assert.deepEqual(
				ineligible.lifecycle.eligibleProfileRequests(ineligible.visit),
				[],
				"subframe, unavailable-frame, non-GET/fetch/path, and completed requests must be ineligible",
			);
			assert.deepEqual(ineligible.failures, []);

			const wrongSource = acceptedLifecycle({
				url: "http://127.0.0.1:4173/#/attention",
			});
			const wrongSourceRequest = new FakeRequest({
				frame: wrongSource.page.mainFrame(),
			});
			wrongSource.page.emit("request", wrongSourceRequest);
			wrongSource.page.setUrl(
				"http://127.0.0.1:4173/#/changes?limit=100&order=change_id_asc",
			);
			assert.equal(
				wrongSource.lifecycle.certifyChangesVisit(
					wrongSource.visit,
					wrongSource.visit.intendedHash,
				),
				true,
			);
			assert.deepEqual(
				wrongSource.lifecycle.eligibleProfileRequests(wrongSource.visit),
				[],
			);

			const staleGeneration = acceptedLifecycle();
			const stalePoll = new FakeRequest({
				frame: staleGeneration.page.mainFrame(),
			});
			staleGeneration.page.emit("request", stalePoll);
			assert.equal(
				staleGeneration.lifecycle.certifyChangesVisit(
					staleGeneration.visit,
					staleGeneration.visit.intendedHash,
				),
				true,
			);
			const replacementRoot = new FakeRequest({
				frame: staleGeneration.page.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			staleGeneration.page.emit("request", replacementRoot);
			staleGeneration.page.emit("domcontentloaded");
			assert.equal(
				staleGeneration.lifecycle.requestRecord(stalePoll).status,
				"retired",
			);
			assert.deepEqual(
				staleGeneration.lifecycle.eligibleProfileRequests(
					staleGeneration.visit,
				),
				[],
			);

			const negativePage = new FakePage();
			const negativeFailures = [];
			const negative = createProfileRequestLifecycle({
				page: negativePage,
				primaryBaseUrl: "http://127.0.0.1:4173",
				now: () => timers.now,
				setTimer: timers.setTimeout,
				clearTimer: timers.clearTimeout,
				onLifecycleFailure: (failure) => negativeFailures.push(failure),
				onRequestFailure: () => {},
			});
			const failedNavigation = new FakeRequest({
				frame: negativePage.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			negativePage.emit("request", failedNavigation);
			negativePage.emit("requestfailed", failedNavigation);
			negativePage.emit("domcontentloaded");
			assert.equal(negative.state().committedDocumentGeneration, 0);
			const overlapOne = new FakeRequest({
				frame: negativePage.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			const overlapTwo = new FakeRequest({
				frame: negativePage.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			negativePage.emit("request", overlapOne);
			negativePage.emit("request", overlapTwo);
			negativePage.emit("domcontentloaded");
			assert.equal(negative.state().committedDocumentGeneration, 0);
			const subframe = new FakeFrame(() => "http://127.0.0.1:4173/frame");
			negativePage.emit(
				"request",
				new FakeRequest({ frame: subframe, navigation: true }),
			);
			negativePage.emit("domcontentloaded");
			assert.equal(negative.state().committedDocumentGeneration, 0);
			negativePage.emit(
				"request",
				new FakeRequest({ frameUnavailable: true, navigation: false }),
			);
			negativePage.emit(
				"request",
				new FakeRequest({ frame: null, navigation: false }),
			);
			negativePage.emit(
				"request",
				new FakeRequest({ frame: null, navigation: true }),
			);
			negativePage.emit(
				"request",
				new FakeRequest({ frameUnavailable: true, navigation: true }),
			);
			assert.equal(
				negativeFailures.filter((failure) =>
					/frame.*unavailable.*navigation/i.test(failure.detail),
				).length,
				2,
				"null and throwing navigation-frame lookups must both fail fatally",
			);
			assert.ok(
				negativeFailures.some((failure) => /overlap|unrelated/i.test(failure.detail)),
			);
			return true;
		},
	);
	assert.equal(result, true);
});

test("D70 production settlement is bounded, settle-once, and capability-redacted", async () => {
	const result = await runD70BrowserSelftest(
		async ({
			createProfileRequestLifecycle,
			createDiagnostics,
			recordProfileSettlementTimeout,
			settlementTimeoutMs,
		}) => {
			const beforeJoin = createBoundProfileTransition({
				createProfileRequestLifecycle,
			});
			beforeJoin.timers.advanceTo(100_000);
			const beforeJoinPromise = beforeJoin.lifecycle.enterSettlementJoin(
				beforeJoin.arm.transition,
			);
			beforeJoin.timers.advanceTo(129_999);
			beforeJoin.page.emit("requestfinished", beforeJoin.request);
			assert.equal((await beforeJoinPromise).outcome, "requestfinished");
			beforeJoin.timers.advanceTo(130_000);
			assert.equal(beforeJoin.arm.transition.terminalHistory.length, 1);

			const timedOut = createBoundProfileTransition({
				createProfileRequestLifecycle,
				sourceUrl:
					"http://127.0.0.1:4173/#/changes?limit=100&order=change_id_asc&token=bootstrap-secret",
				targetHash:
					"#/timeline?limit=100&order=desc&token=destination-secret",
			});
			const timeoutPromise = timedOut.lifecycle.enterSettlementJoin(
				timedOut.arm.transition,
			);
			timedOut.timers.advanceTo(settlementTimeoutMs, { run: false });
			timedOut.timers.flushDue();
			const timeout = await timeoutPromise;
			assert.equal(timeout.outcome, "timeout");
			assert.equal(
				timedOut.lifecycle.transitionForRequest(timedOut.request),
				null,
				"timeout must detach exact Request ownership before resolution",
			);
			timedOut.page.emit("requestfailed", timedOut.request);
			assert.equal(timedOut.requestFailures.length, 1);
			assert.equal(timedOut.requestFailures[0].transition, null);
			assert.equal(timedOut.arm.transition.terminalHistory.length, 1);

			const diagnostics = createDiagnostics();
			await diagnostics.section("D70 settlement", async () => {
				recordProfileSettlementTimeout(diagnostics, "profile settlement", timeout);
			});
			const report = diagnostics.result({ screenshotCount: 0 });
			assert.equal(report.status, "failed");
			assert.equal(report.globalInvalid, false);
			assert.equal(report.failures.length, 1);
			assert.deepEqual(Object.keys(timeout.diagnostic).sort(), [
				"candidateCount",
				"destinationOutcome",
				"documentGeneration",
				"method",
				"outcome",
				"path",
				"requestAgeMs",
				"requestOrdinal",
				"resourceType",
				"routeVisitId",
				"sourceHash",
				"targetHash",
				"terminalHistory",
				"timeoutMs",
			]);
			const serialized = JSON.stringify(report.failures[0]);
			assert.doesNotMatch(
				serialized,
				/bootstrap-secret|destination-secret|authorization|bearer|actor:|store content|response body/i,
			);
			assert.match(serialized, /requestOrdinal/);
			assert.match(serialized, /documentGeneration/);
			assert.match(serialized, /routeVisitId/);
			assert.match(serialized, /terminalHistory/);

			const terminalFirst = createBoundProfileTransition({
				createProfileRequestLifecycle,
			});
			const terminalFirstPromise = terminalFirst.lifecycle.enterSettlementJoin(
				terminalFirst.arm.transition,
			);
			terminalFirst.timers.advanceTo(settlementTimeoutMs, { run: false });
			terminalFirst.page.emit("requestfailed", terminalFirst.request);
			terminalFirst.timers.flushDue();
			assert.equal((await terminalFirstPromise).outcome, "requestfailed");
			assert.equal(terminalFirst.arm.transition.terminalHistory.length, 1);

			const timeoutFirst = createBoundProfileTransition({
				createProfileRequestLifecycle,
			});
			const timeoutFirstPromise = timeoutFirst.lifecycle.enterSettlementJoin(
				timeoutFirst.arm.transition,
			);
			timeoutFirst.timers.advanceTo(settlementTimeoutMs, { run: false });
			timeoutFirst.timers.flushDue();
			timeoutFirst.page.emit("requestfailed", timeoutFirst.request);
			assert.equal((await timeoutFirstPromise).outcome, "timeout");
			assert.equal(timeoutFirst.arm.transition.terminalHistory.length, 1);

			for (const [event, expected] of [
				["response", "response"],
				["requestfinished", "requestfinished"],
				["requestfailed", "requestfailed"],
			]) {
				const terminal = createBoundProfileTransition({
					createProfileRequestLifecycle,
				});
				const promise = terminal.lifecycle.enterSettlementJoin(
					terminal.arm.transition,
				);
				terminal.page.emit(
					event,
					event === "response"
						? new FakeResponse(terminal.request)
						: terminal.request,
				);
				assert.equal((await promise).outcome, expected);
			}

			const replaced = createBoundProfileTransition({
				createProfileRequestLifecycle,
			});
			const replacementNavigation = new FakeRequest({
				frame: replaced.page.mainFrame(),
				navigation: true,
				resourceType: "document",
			});
			replaced.page.emit("request", replacementNavigation);
			replaced.page.emit("domcontentloaded");
			assert.equal(
				(
					await replaced.lifecycle.enterSettlementJoin(replaced.arm.transition)
				).outcome,
				"document-replaced",
			);
			return true;
		},
	);
	assert.equal(result, true);
});

test("D70 failure cleanup retires real early-assertion and deadline process groups", async () => {
	for (const failure of ["early assertion", "deadline"]) {
		const cleanup = [];
		const context = { after: (callback) => cleanup.push(callback) };
		let proof;
		try {
			await assert.rejects(runD70ShellSelftest(context, "timeout", failure === "early assertion"
				? { afterLaunch: () => assert.fail("injected early assertion") }
				: { timeoutMs: 1 }), failure === "early assertion" ? /injected early assertion/ : /exceeded/);
		} finally {
			assert.equal(cleanup.length, 1);
			proof = await cleanup[0]();
		}
		assert.equal(proof.groups.length, 2);
		assert.ok(proof.signals.length > 0, "the failure must leave live test processes for cleanup");
		assert.deepEqual(proof.after, []);
		console.log(`failure cleanup ${failure}: ${JSON.stringify(proof)}`);
	}
});

test("D70 cleanup rejects reused process identities", () => {
	const process = { pid: 40, processGroupId: 40, startedAt: "Mon Dec 1 20:00:00 2026" };
	assert.equal(sameSelftestProcess(process, { ...process }), true);
	assert.equal(sameSelftestProcess(process, { ...process, startedAt: "Mon Dec 1 20:00:01 2026" }), false);
	assert.equal(sameSelftestProcess(process, { ...process, processGroupId: 41 }), false);
	const groups = new Map([[40, [process]]]);
	assert.throws(() => refreshD70GroupWitnesses(groups, [{ ...process, startedAt: "later" }]), /identity changed/);
	assert.deepEqual(groups.get(40), [process], "identity refusal must not enroll a reused PGID");
	refreshD70GroupWitnesses(groups, []);
	refreshD70GroupWitnesses(groups, [{ ...process, startedAt: "later" }]);
	assert.equal(groups.size, 0, "retired groups stay retired");
});

test("D70 shell stage helper publishes live terminal evidence and reaps its process group", async (t) => {
	const expectations = [
		{
			caseName: "exit-0",
			expectedCode: 0,
			terminalCode: 0,
			winner: "exit",
			cleanup: "complete",
		},
		{
			caseName: "exit-23",
			expectedCode: 23,
			terminalCode: 23,
			winner: "exit",
			cleanup: "complete",
		},
		{
			caseName: "timeout",
			expectedCode: 124,
			terminalCode: 124,
			winner: "timeout",
			cleanup: "complete",
		},
		{
			caseName: "signal-int",
			signal: "SIGINT",
			expectedCode: 130,
			terminalCode: 130,
			terminalSignal: "INT",
			winner: "signal",
			cleanup: "complete",
		},
		{
			caseName: "signal-term",
			signal: "SIGTERM",
			expectedCode: 143,
			terminalCode: 143,
			terminalSignal: "TERM",
			winner: "signal",
			cleanup: "complete",
		},
		{
			caseName: "precedence-exit-timeout",
			expectedCode: 0,
			terminalCode: 0,
			winner: "exit",
			cleanup: "complete",
		},
		{
			caseName: "precedence-timeout-exit",
			expectedCode: 124,
			terminalCode: 124,
			winner: "timeout",
			cleanup: "complete",
		},
		{
			caseName: "heartbeat-failed",
			expectedCode: 125,
			terminalCode: 125,
			winner: "internal",
			cleanup: "complete",
		},
		{
			caseName: "heartbeat-late",
			expectedCode: 125,
			terminalCode: 125,
			winner: "internal",
			cleanup: "complete",
		},
		{
			caseName: "heartbeat-render-hung",
			expectedCode: 0,
			terminalCode: 0,
			winner: "exit",
			cleanup: "complete",
		},
		{
			caseName: "ps-failed",
			expectedCode: 125,
			terminalCode: 0,
			winner: "exit",
			cleanup: "failed",
		},
	];
	for (const {
		caseName,
		cleanup,
		expectedCode,
		signal = null,
		terminalCode,
		terminalSignal = null,
		winner,
	} of expectations) {
		const execution = await runD70ShellSelftest(t, caseName, { signal });
		assert.equal(
			execution.exit.code,
			expectedCode,
			`${caseName} exit mismatch: ${execution.stderr}`,
		);
		assert.equal(execution.exit.signal, null);
		const startBytes = await readFile(
			join(execution.root, "logs", "browser-stage-start.json"),
			"utf8",
		);
		const heartbeatBytes = await readFile(
			join(execution.root, "logs", "browser-stage-heartbeat.log"),
			"utf8",
		);
		const terminalPath = join(
			execution.root,
			"logs",
			"browser-stage-terminal.json",
		);
		const terminalBytes = await readFile(terminalPath, "utf8");
		const start = JSON.parse(startBytes);
		const terminal = JSON.parse(terminalBytes);
		assert.equal(start.schema, "pointbreak.browser-stage-start");
		assert.equal(start.version, 1);
		assert.equal(start.mode, "selftest");
		assert.equal(terminal.schema, "pointbreak.browser-stage-terminal");
		assert.equal(terminal.version, 1);
		assert.equal(terminal.winner, winner);
		assert.equal(terminal.exitCode, terminalCode);
		assert.equal(terminal.signal, terminalSignal);
		assert.equal(terminal.runCodeGroupCleanup, cleanup);
		assert.equal(terminal.browserSessionCleanup, "pending");
		assert.match(execution.stdout, /pointbreak\.browser-stage-terminal/);
		const heartbeats = heartbeatBytes
			.trim()
			.split("\n")
			.filter(Boolean)
			.map((line) => JSON.parse(line));
		assert.ok(heartbeats.length >= 1);
		if (caseName === "timeout") assert.equal(heartbeats.length, 1);
		for (const heartbeat of heartbeats) {
			assert.deepEqual(Object.keys(heartbeat).sort(), [
				"childAlive",
				"elapsedSeconds",
				"gateLogBytes",
				"latestScreenshot",
				"mode",
				"screenshotCount",
			]);
		}
		assert.doesNotMatch(
			`${startBytes}${heartbeatBytes}${terminalBytes}`,
			/token|authorization|bearer|actor:|store content|response body/i,
		);
		assert.equal(await processExists(terminal.childPid), false);
		const descendantPath = join(execution.root, "fake-descendant.pid");
		const descendantPid = Number(
			(await readFile(descendantPath, "utf8")).trim(),
		);
		assert.equal(await processExists(descendantPid), false);
		for (const workerPid of [
			...execution.workerPids,
			...execution.workerTimerPids,
		]) {
			assert.equal(await processExists(workerPid), false);
		}
		let renderPidBytes = null;
		try {
			renderPidBytes = await readFile(
				join(execution.root, "heartbeat-render.pid"),
				"utf8",
			);
		} catch (error) {
			if (error?.code !== "ENOENT") throw error;
		}
		if (renderPidBytes !== null) {
			assert.equal(await processExists(Number(renderPidBytes.trim())), false);
		}
		assert.deepEqual(
			(await processTable())
				.filter(
					(process) => process.processGroupId === terminal.processGroupId,
				)
				.map((process) => process.pid),
			[],
			`${caseName} left members in the recorded process group`,
		);
		await delay(100);
		assert.equal(await readFile(terminalPath, "utf8"), terminalBytes);
		assert.equal(
			await readFile(
				join(execution.root, "logs", "browser-stage-heartbeat.log"),
				"utf8",
			),
			heartbeatBytes,
		);
		await assert.rejects(
			readFile(join(execution.root, "logs", "browser-result.json")),
			/ENOENT/,
		);
		await assert.rejects(
			readFile(join(execution.root, "manifest.json")),
			/ENOENT/,
		);
	}
});

test("heartbeat worker judges delayed dispatch against the publication deadline", async (t) => {
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const helpers = shell.slice(
		shell.indexOf("atomic_publish_stage_json()"),
		shell.indexOf("browser_stage_watchdog_worker()"),
	);
	for (const [name, dispatch, publication, renderCode, reason] of [
		["late dispatch within reserve", 114, 114, 0, null],
		["publication at deadline", 115, 115, 0, null],
		["dispatch past deadline", 116, 116, 0, "dispatch-deadline"],
		["publication past deadline", 113, 116, 0, "publication-deadline"],
		["render failure", 113, 113, 7, "render-failed"],
	]) {
		await t.test(name, async () => {
			const root = await mkdtemp(join(tmpdir(), "pointbreak-heartbeat-clock-"));
			try {
				const child = spawn(
					process.env.POINTBREAK_BROWSER_STAGE_SELFTEST_BASH ?? "bash",
					[
						"-c",
						`
set -euo pipefail
${helpers}
probe_root="$1"
stage_internal_log="$probe_root/internal.jsonl"
printf '0' >"$probe_root/clock-call"
: >"$probe_root/heartbeat"
date() {
  local call="$(<"$probe_root/clock-call")"
  printf '%s' "$((call + 1))" >"$probe_root/clock-call"
  case "$call" in 0|1) printf '100';; 2) printf '${dispatch}';; *) printf '${publication}';; esac
}
# Control scheduling only; the integration tests below exercise the real guard/process tree.
browser_stage_heartbeat_deadline_guard() { :; }
render_browser_stage_heartbeat() { printf '{}\\n'; return ${renderCode}; }
sleep() { if [ -s "$probe_root/heartbeat" ]; then kill -TERM "$$"; fi; }
trap ':' USR2
browser_stage_heartbeat_worker selftest 0 "$$" "$probe_root" /dev/null "$probe_root/heartbeat" 15 2 "$$"
`,
						"heartbeat-clock",
						root,
					],
					{ stdio: ["ignore", "pipe", "pipe"], timeout: 2_000 },
				);
				let stderr = "";
				child.stderr.on("data", (chunk) => {
					stderr += chunk;
				});
				const exit = await new Promise((resolve, reject) => {
					child.once("error", reject);
					child.once("close", (code, signal) => resolve({ code, signal }));
				});
				assert.deepEqual(exit, { code: reason ? 1 : 0, signal: null }, stderr);
				const heartbeat = await readFile(join(root, "heartbeat"), "utf8");
				if (reason === null) {
					assert.equal(heartbeat, "{}\n");
					await assert.rejects(
						readFile(join(root, "internal.jsonl")),
						/ENOENT/,
					);
				} else {
					const failures = (
						await readFile(join(root, "internal.jsonl"), "utf8")
					)
						.trim()
						.split("\n")
						.map((line) => JSON.parse(line));
					assert.deepEqual(failures, [
						{ reason, observedSeconds: publication, deadlineSeconds: 115 },
					]);
					if (reason !== "publication-deadline") assert.equal(heartbeat, "");
				}
			} finally {
				await rm(root, { recursive: true, force: true });
			}
		});
	}
});

test("D79 heartbeat reserve publishes bounded work and fails a hung render internally", async (t) => {
	const caseNames = ["heartbeat-render-bounded", "heartbeat-render-deadline"];
	const executions = await Promise.all(
		caseNames.map((caseName) =>
			runD70ShellSelftest(t, caseName, { timeoutMs: 10_000 }),
		),
	);
	const results = await Promise.all(
		executions.map(async (execution, index) => {
			const terminalPath = join(
				execution.root,
				"logs",
				"browser-stage-terminal.json",
			);
			const heartbeatPath = join(
				execution.root,
				"logs",
				"browser-stage-heartbeat.log",
			);
			const terminalBytes = await readFile(terminalPath, "utf8");
			const heartbeatBytes = await readFile(heartbeatPath, "utf8");
			const terminal = JSON.parse(terminalBytes);
			return {
				caseName: caseNames[index],
				execution,
				heartbeatBytes,
				heartbeatPath,
				terminal,
				terminalBytes,
				terminalPath,
			};
		}),
	);

	assert.deepEqual(
		results.map(({ caseName, execution, terminal }) => ({
			caseName,
			exitCode: execution.exit.code,
			exitSignal: execution.exit.signal,
			terminalCode: terminal.exitCode,
			winner: terminal.winner,
		})),
		[
			{
				caseName: "heartbeat-render-bounded",
				exitCode: 0,
				exitSignal: null,
				terminalCode: 0,
				winner: "exit",
			},
			{
				caseName: "heartbeat-render-deadline",
				exitCode: 125,
				exitSignal: null,
				terminalCode: 125,
				winner: "internal",
			},
		],
	);

	for (const {
		execution,
		heartbeatBytes,
		heartbeatPath,
		terminal,
		terminalBytes,
		terminalPath,
	} of results) {
		assert.ok(execution.durationMs < 10_000);
		const descendantPid = Number(
			(
				await readFile(join(execution.root, "fake-descendant.pid"), "utf8")
			).trim(),
		);
		const privatePids = await Promise.all(
			[
				"heartbeat-render.pid",
				"heartbeat-guard.pid",
				"heartbeat-guard-timer.pid",
			].map(async (name) =>
				Number((await readFile(join(execution.root, name), "utf8")).trim()),
			),
		);
		for (const pid of [
			terminal.childPid,
			descendantPid,
			...execution.workerPids,
			...execution.workerTimerPids,
			...privatePids,
		]) {
			assert.equal(await processExists(pid), false);
		}
		assert.deepEqual(
			(await processTable())
				.filter((process) => process.processGroupId === terminal.processGroupId)
				.map((process) => process.pid),
			[],
		);
		for (const heartbeat of heartbeatBytes
			.trim()
			.split("\n")
			.filter(Boolean)
			.map((line) => JSON.parse(line))) {
			assert.deepEqual(Object.keys(heartbeat).sort(), [
				"childAlive",
				"elapsedSeconds",
				"gateLogBytes",
				"latestScreenshot",
				"mode",
				"screenshotCount",
			]);
		}
		await delay(100);
		assert.equal(await readFile(terminalPath, "utf8"), terminalBytes);
		assert.equal(await readFile(heartbeatPath, "utf8"), heartbeatBytes);
		await assert.rejects(
			readFile(join(execution.root, "logs", "browser-result.json")),
			/ENOENT/,
		);
		await assert.rejects(
			readFile(join(execution.root, "manifest.json")),
			/ENOENT/,
		);
	}

	const bounded = results[0];
	assert.deepEqual(bounded.terminal.internalFailures, []);
	assert.equal(
		results[1].terminal.internalFailures[0].reason,
		"render-deadline",
	);
	assert.ok(
		results[1].terminal.internalFailures[0].observedSeconds >
			results[1].terminal.internalFailures[0].deadlineSeconds,
	);
	await readFile(
		join(bounded.execution.root, "heartbeat-render-bounded-published"),
	);
	const boundedHeartbeats = bounded.heartbeatBytes
		.trim()
		.split("\n")
		.filter(Boolean)
		.map((line) => JSON.parse(line));
	assert.ok(boundedHeartbeats.length >= 2);
	assert.ok(
		boundedHeartbeats.slice(1).some(({ elapsedSeconds }) => elapsedSeconds <= 4),
	);
});

test("D70 stage contracts are production-bounded, inventoried, and documented", async () => {
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const readme = await readFile(new URL("./README.md", import.meta.url), "utf8");
	assert.match(browser, /PROFILE_SUPERSESSION_SETTLEMENT_TIMEOUT_MS\s*=\s*30_000/);
	assert.match(browser, /__pointbreakD70Selftest/);
	assert.match(
		browser,
		/profileSupersessionArm === "required"[\s\S]*profileRequestsBeforeNavigation\.length === 0[\s\S]*navigationPerformed: false[\s\S]*profileSupersessionOutcome: "completed-before-navigation"/,
	);
	assert.match(shell, /BROWSER_PROGRAM_TIMEOUT_SECONDS=600/);
	assert.match(shell, /BROWSER_STAGE_HEARTBEAT_SECONDS=15/);
	assert.match(shell, /BROWSER_STAGE_HEARTBEAT_RENDER_RESERVE_SECONDS=2/);
	assert.match(shell, /BROWSER_STAGE_GROUP_CLEANUP_SECONDS=10/);
	assert.match(
		shell,
		/set -m[\s\S]*\) >"\$stage_gate_log" 2>&1 &[\s\S]*child_pid=\$![\s\S]*set \+m/,
	);
	assert.match(shell, /command in[\s\S]*\bps\b/);
	const heartbeatGuard = shell.slice(
		shell.indexOf("browser_stage_heartbeat_deadline_guard()"),
		shell.indexOf("browser_stage_heartbeat_worker()"),
	);
	assert.match(heartbeatGuard, /trap 'cleanup_heartbeat_guard' EXIT/);
	assert.match(heartbeatGuard, /trap 'exit 0' TERM INT/);
	assert.match(
		heartbeatGuard,
		/\[ "\$now_seconds" -le "\$next_deadline" \] \|\| break/,
	);
	assert.match(
		heartbeatGuard,
		/wait_seconds="\$\(\(next_deadline - now_seconds \+ 1\)\)"/,
	);
	assert.ok(
		heartbeatGuard.indexOf('wait "$guard_timer_pid"') <
			heartbeatGuard.indexOf('record_browser_stage_internal render-deadline'),
		"the guard must prove the first recorded second after the deadline before signaling",
	);
	const heartbeatWorker = shell.slice(
		shell.indexOf("browser_stage_heartbeat_worker()"),
		shell.indexOf("browser_stage_watchdog_worker()"),
	);
	assert.match(heartbeatWorker, /local heartbeat_render_reserve_seconds="\$8"/);
	assert.match(heartbeatWorker, /local supervisor_pid="\$9"/);
	assert.match(heartbeatWorker, /trap 'cleanup_heartbeat_worker' EXIT/);
	assert.match(heartbeatWorker, /trap 'exit 0' TERM INT/);
	assert.match(
		heartbeatWorker,
		/POINTBREAK_BROWSER_STAGE_SELFTEST_TIMEOUT_HEARTBEAT_IDLE[\s\S]*sleep "\$heartbeat_seconds" &[\s\S]*timer_pid=\$![\s\S]*wait "\$timer_pid" \|\| exit 0/,
	);
	assert.equal(
		(
			shell.match(/POINTBREAK_BROWSER_STAGE_SELFTEST_TIMEOUT_HEARTBEAT_IDLE/g) ??
			[]
		).length,
		2,
		"the watchdog-only heartbeat isolation must stay private to its worker and case",
	);
	const dispatch = heartbeatWorker.indexOf(
		'dispatch_at="$((next_deadline - heartbeat_render_reserve_seconds))"',
	);
	const guardStart = heartbeatWorker.indexOf(
		'browser_stage_heartbeat_deadline_guard "$next_deadline" "$supervisor_pid" &',
	);
	const renderStart = heartbeatWorker.indexOf(
		"      render_browser_stage_heartbeat \\",
	);
	const append = heartbeatWorker.indexOf(
		'printf \'%s\\n\' "$document" >>"$stage_heartbeat_log"',
	);
	const latenessCheck = heartbeatWorker.indexOf(
		'if [ "$now_seconds" -gt "$next_deadline" ]',
		append,
	);
	const guardStop = heartbeatWorker.indexOf(
		"    stop_heartbeat_guard",
		latenessCheck,
	);
	const deadlineAdvance = heartbeatWorker.indexOf(
		'next_deadline="$((next_deadline + heartbeat_seconds))"',
	);
	assert.ok(
		dispatch >= 0 &&
			guardStart > dispatch &&
			renderStart > guardStart &&
			append > renderStart &&
			latenessCheck > append &&
			guardStop > latenessCheck &&
			deadlineAdvance > guardStop,
		"recurring work must dispatch early, remain guarded through append/postflight, and advance from its anchor",
	);
	assert.doesNotMatch(heartbeatWorker, /next_deadline=.*now_seconds/);
	const helper = shell.slice(
		shell.indexOf("run_browser_program_stage()"),
		shell.indexOf("browser_stage_selftest_child()"),
	);
	assert.match(
		helper,
		/local heartbeat_render_reserve_seconds="\$6"[\s\S]*local cleanup_seconds="\$7"[\s\S]*shift 7/,
	);
	for (const sourcePin of [
		'case "$heartbeat_seconds" in',
		'case "$heartbeat_render_reserve_seconds" in',
		'[ "$heartbeat_seconds" -gt 0 ] || return 125',
		'[ "$heartbeat_render_reserve_seconds" -lt "$heartbeat_seconds" ] || return 125',
	]) {
		assert.ok(helper.includes(sourcePin), `missing reserve validation: ${sourcePin}`);
	}
	assert.match(
		shell,
		/"\$browser_stage_selftest_heartbeat_seconds"[\s\S]{0,120}"\$browser_stage_selftest_render_reserve_seconds" 2/,
	);
	assert.match(
		shell,
		/"\$BROWSER_STAGE_HEARTBEAT_SECONDS"[\s\S]{0,120}"\$BROWSER_STAGE_HEARTBEAT_RENDER_RESERVE_SECONDS"[\s\S]{0,120}"\$BROWSER_STAGE_GROUP_CLEANUP_SECONDS"/,
	);
	const selftestConfig = shell.slice(
		shell.indexOf("browser_stage_selftest_timeout=2"),
		shell.indexOf("browser_stage_selftest_status=0"),
	);
	assert.match(
		selftestConfig,
		/browser_stage_selftest_timeout=2[\s\S]*browser_stage_selftest_heartbeat_seconds=1[\s\S]*browser_stage_selftest_render_reserve_seconds=0/,
	);
	assert.match(
		selftestConfig,
		/timeout\) export POINTBREAK_BROWSER_STAGE_SELFTEST_TIMEOUT_HEARTBEAT_IDLE=1 ;;/,
	);
	for (const caseName of [
		"heartbeat-render-bounded",
		"heartbeat-render-deadline",
	]) {
		const caseStart = selftestConfig.indexOf(`${caseName})`);
		const caseEnd = selftestConfig.indexOf(";;", caseStart);
		const caseBlock = selftestConfig.slice(caseStart, caseEnd);
		assert.match(caseBlock, /browser_stage_selftest_timeout=8/);
		assert.match(caseBlock, /browser_stage_selftest_heartbeat_seconds=4/);
		assert.match(
			caseBlock,
			/browser_stage_selftest_render_reserve_seconds=2/,
		);
	}
	assert.match(
		helper,
		/shell_group_id=""[\s\S]*read_process_group_id "\$\$"[\s\S]*is_positive_process_id "\$shell_group_id"/,
	);
	assert.ok(
		helper.indexOf("trap 'observe_browser_stage_terminal signal 130 INT") <
			helper.indexOf('atomic_publish_stage_json "$stage_start"'),
		"handled stage signals must be owned before the start receipt is published",
	);
	assert.ok(
		helper.lastIndexOf("trap - INT TERM USR1") >
			helper.lastIndexOf('atomic_publish_stage_json "$stage_terminal"'),
		"handled stage signals must remain owned through terminal publication",
	);
	const browserStageCall = shell.indexOf("run_browser_program_stage ", 1);
	const browserResultParserCall = shell.indexOf(
		'node "$browser_result_parser"',
		browserStageCall,
	);
	const browserResultStatusArgument = shell.indexOf(
		'"$log_dir/browser-gate.log" "$browser_result" "$browser_gate_status"',
		browserResultParserCall,
	);
	assert.ok(
		browserResultParserCall > browserStageCall &&
			browserResultStatusArgument > browserResultParserCall,
		"browser-result publication must pass the exact stage status through the strict parser",
	);
	assert.doesNotMatch(
		shell.slice(shell.indexOf("usage()"), shell.indexOf("EOF", shell.indexOf("usage()"))),
		/POINTBREAK_BROWSER_STAGE_SELFTEST/,
	);
	for (const path of [
		"logs/browser-stage-start.json",
		"logs/browser-stage-heartbeat.log",
		"logs/browser-stage-terminal.json",
	]) {
		assert.match(shell, new RegExp(path.replaceAll("/", "\\/")));
		assert.match(readme, new RegExp(path.replaceAll("/", "\\/")));
	}
	assert.match(readme, /run-code[^.]*600 seconds/i);
	assert.match(readme, /heartbeat[^.]*15 seconds/i);
	assert.match(readme, /process group[\s\S]*10 seconds/i);
	assert.match(readme, /browser session cleanup[\s\S]*pending/i);
	assert.match(readme, /timeout[\s\S]*browser-result\.json[\s\S]*manifest\.json/i);
});

test("retained-master Back waits for the complete destination state", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const helperStart = source.indexOf(
		"const waitForRetainedMasterDestination =",
	);
	assert.notEqual(helperStart, -1, "missing retained-master destination wait");
	const helper = source.slice(
		helperStart,
		source.indexOf("\n\tconst ", helperStart + 1),
	);
	assert.match(
		helper,
		/URLSearchParams[\s\S]*normalize\(location\.hash\)[\s\S]*split-closed[\s\S]*detail\?\.inert[\s\S]*aria-hidden[\s\S]*master\?\.contains\(document\.activeElement\)/,
		"Back readiness must normalize the route and combine it with closed, hidden, retained-master state",
	);
	const sectionStart = source.indexOf(
		'await diagnostics.section("Exact detail and reading"',
	);
	const sectionEnd = source.indexOf(
		'await diagnostics.section("Exact resource availability"',
		sectionStart,
	);
	const section = source.slice(sectionStart, sectionEnd);
	const click = section.indexOf('await page.locator("#detail-back").click();');
	const wait = section.indexOf(
		"await waitForRetainedMasterDestination(",
		click,
	);
	const assertion = section.indexOf("const narrowDetailClosed", click);
	assert.ok(
		click >= 0 && wait > click && assertion > wait,
		"the complete Back wait must precede every sampled destination assertion",
	);
});

test("full return journeys await complete semantic destinations", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const helperStart = source.indexOf(
		"const waitForRetainedMasterDestination =",
	);
	assert.notEqual(
		helperStart,
		-1,
		"the retained-master predicate must have a viewport-neutral name",
	);
	const helper = source.slice(
		helperStart,
		source.indexOf("\n\tconst ", helperStart + 1),
	);
	assert.match(
		helper,
		/URLSearchParams[\s\S]*normalize\(location\.hash\)[\s\S]*split-closed[\s\S]*detail\?\.inert[\s\S]*aria-hidden[\s\S]*master\?\.contains\(document\.activeElement\)/,
		"retained-master readiness must preserve route, closed, hidden, inert, and focus predicates",
	);

	const timelineStart = source.indexOf(
		'await diagnostics.section("Timeline keyboard and exact detail"',
	);
	const timelineEnd = source.indexOf(
		'await diagnostics.section("Timeline follow and stale continuation"',
		timelineStart,
	);
	assert.ok(timelineStart >= 0 && timelineEnd > timelineStart);
	const timeline = source.slice(timelineStart, timelineEnd);
	const timelineClick = timeline.lastIndexOf(
		'await page.locator("#detail-back").click();',
	);
	const timelineRoute = timeline.indexOf(
		"await waitForTimelineRoute(narrowTimelineHash);",
		timelineClick,
	);
	const timelineDestination = timeline.indexOf(
		"await waitForRetainedMasterDestination(",
		timelineRoute,
	);
	const timelineAssertion = timeline.indexOf(
		'"narrow Timeline event return"',
		timelineDestination,
	);
	assert.ok(
		timelineClick >= 0 &&
			timelineRoute > timelineClick &&
			timelineDestination > timelineRoute &&
			timelineAssertion > timelineDestination,
		"full Timeline return must keep its route/dataset wait, then await retained-master completion before sampling inertness",
	);

	const changesStart = source.indexOf(
		'await diagnostics.section("Changes keyboard and filters"',
	);
	const changesEnd = source.indexOf(
		'await diagnostics.section("Change topology cards"',
		changesStart,
	);
	assert.ok(changesStart >= 0 && changesEnd > changesStart);
	const changes = source.slice(changesStart, changesEnd);
	const changesEscape = changes.indexOf('await page.keyboard.press("Escape");');
	const changesDestination = changes.indexOf(
		"await waitForRetainedMasterDestination(",
		changesEscape,
	);
	const viewFocus = changes.indexOf("await viewToggle.focus();", changesEscape);
	const changesTraversal = changes.indexOf(
		"await traverseChangesTerminalAndFirst();",
		changesEscape,
	);
	assert.ok(
		changesEscape >= 0 &&
			changesDestination > changesEscape &&
			viewFocus > changesDestination &&
		changesTraversal > viewFocus,
		"full Changes return must complete its retained master before View and shared G-to-g traversal",
	);

	const exactStart = source.indexOf(
		'await diagnostics.section("Exact Revision selection and history"',
	);
	const exactEnd = source.indexOf(
		'await diagnostics.section("Shared Revision membership"',
		exactStart,
	);
	assert.ok(exactStart >= 0 && exactEnd > exactStart);
	const exact = source.slice(exactStart, exactEnd);
	const lateJourney = exact.slice(exact.indexOf("const revisionHash ="));
	assert.match(
		lateJourney,
		/const revisionHash = await hash\(\);[\s\S]*const revisionRoute = revisionHash\.slice\(2\);/,
		"the full exact journey must retain its accepted Revision identity",
	);
	assert.match(
		lateJourney,
		/const resourceReady = await page\.waitForFunction\([\s\S]*isAcceptedExactReadingInPage,[\s\S]*expectedHash: resourceHash,[\s\S]*expectedRoute: resourceRoute,[\s\S]*priorKeys: \{ reading: revisionReadingKey \}[\s\S]*resourceReadiness\.state === "refused"[\s\S]*exact route focus[\s\S]*await page\.goBack\(\)/,
		"resource focus and Back must follow exact accepted resource readiness",
	);
	assert.match(
		lateJourney,
		/await page\.goBack\(\);[\s\S]*const revisionReady = await page\.waitForFunction\([\s\S]*isAcceptedExactReadingInPage,[\s\S]*expectedHash: revisionHash,[\s\S]*expectedRoute: revisionRoute,[\s\S]*priorKeys: \{ reading: resourceReadingKey \}[\s\S]*revisionReadiness\.state === "refused"[\s\S]*await page\.keyboard\.press\("3"\)/,
		"later history must follow exact accepted Back-target Revision readiness",
	);
});

test("return-destinations shakedown closes every executable dependency", async () => {
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const browser = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const readme = await readFile(
		new URL("./README.md", import.meta.url),
		"utf8",
	);
	const flag = "--shakedown-return-destinations";
	const mode = "shakedown-return-destinations";
	const sections = [
		"Shakedown retained Timeline return",
		"Shakedown Changes terminal return",
		"Shakedown parallel-current exact history",
		"Shakedown poll supersession request accounting",
		"Shakedown replace-state poll supersession",
	];
	const screenshots = [
		"shakedown-retained-timeline-return",
		"shakedown-changes-terminal-return",
		"shakedown-parallel-current-exact-history",
		"shakedown-poll-supersession-request-accounting",
		"shakedown-replace-state-poll-supersession",
	];

	assert.match(
		shell,
		/--shakedown-return-destinations\) mode="shakedown-return-destinations"; shift ;;/,
		"the semantic mode must have one explicit parser arm",
	);
	assert.match(
		shell,
		/shakedown\|shakedown-timeline-boundary\|shakedown-exact-history-focus\|shakedown-return-destinations\)/,
		"the semantic mode must share the self-owned shakedown root path",
	);
	assert.match(readme, /--shakedown-return-destinations/);
	const branchStart = browser.indexOf(`if (config.mode === "${mode}")`);
	const fullMatrix = browser.indexOf(
		'await diagnostics.section("Reader readiness"',
	);
	assert.ok(
		branchStart >= 0 && branchStart < fullMatrix,
		"the semantic mode must branch before the full matrix",
	);
	const branchEnd = browser.indexOf(
		'if (config.mode === "shakedown")',
		branchStart,
	);
	assert.ok(
		branchEnd > branchStart && branchEnd < fullMatrix,
		"the semantic mode must remain a closed literal branch",
	);
	const branch = browser.slice(branchStart, branchEnd);
	assert.equal(
		(branch.match(/await diagnostics\.section\(/g) ?? []).length,
		5,
		"the semantic mode must run exactly five independent journeys",
	);
	const sectionStarts = sections.map((name) =>
		branch.indexOf(`await diagnostics.section("${name}"`),
	);
	assert.ok(
		sectionStarts.every((start) => start >= 0) &&
			sectionStarts.every(
				(start, index) => index === 0 || start > sectionStarts[index - 1],
			),
		"the five exact sections must run in ledger order",
	);
	for (const [index, name] of sections.entries()) {
		const end =
			sectionStarts[index + 1] ??
			branch.indexOf(
				"const focusedShakedownResult = diagnostics.result",
				sectionStarts[index],
			);
		const source = branch.slice(sectionStarts[index], end);
		assert.match(source, /setup:/, `${name} must own setup`);
		assert.match(source, /run:/, `${name} must own its transition`);
		assert.match(
			source,
			/teardown: teardownSection/,
			`${name} must own teardown`,
		);
		assert.match(
			source,
			new RegExp(`await screenshot\\("${screenshots[index]}"\\)`),
			`${name} must write its distinct screenshot`,
		);
	}
	const resultIndex = branch.indexOf(
		"const focusedShakedownResult = diagnostics.result",
	);
	assert.ok(
		resultIndex > sectionStarts.at(-1),
		"the aggregate report must be emitted only after all five sections",
	);
	assert.match(branch, /narrow Timeline return/);
	assert.match(branch, /return destinations Changes G/);
	assert.match(branch, /parallel-current resource readiness/);

	const changesSection = branch.slice(sectionStarts[1], sectionStarts[2]);
	assert.match(
		changesSection,
		/const changesQuery = "limit=1&order=change_id_asc";/,
		"the focused Changes section must use the guaranteed pagination query",
	);
	assert.match(
		changesSection,
		/page\.request\.get\([\s\S]*\/api\/v2\/changes\?\$\{changesQuery\}[\s\S]*Authorization:\s*`Bearer \$\{config\.server\.token\}`/,
		"the typed Changes preflight must use the exact Inspector bearer credential",
	);
	assert.match(changesSection, /changesPageResponse\.status\(\)[\s\S]*200/);
	assert.match(
		changesSection,
		/changesPage\.schema === "pointbreak\.inspect-changes-page"/,
	);
	assert.match(changesSection, /changesPage\.version === 1/);
	assert.match(changesSection, /changesPage\.changes\.length === 1/);
	assert.match(
		changesSection,
		/typeof changesPage\.next === "string"[\s\S]*changesPage\.next\.length > 0/,
	);
	assert.match(
		changesSection,
		/typeof changesPage\.last === "string"[\s\S]*changesPage\.last\.length > 0/,
	);
	assert.match(
		changesSection,
		/listKey\.projectionStamp === expected\.projectionStamp[\s\S]*listKey\.last === expected\.last[\s\S]*targetAfter === expected\.last[\s\S]*targetRoute !== location\.hash/,
		"the preflight response must be bound to the exact rendered list and terminal capability",
	);
	const changesOpen = branch.indexOf('"return destinations Changes setup",');
	const changesCursorFocus = branch.indexOf(
		'await page.locator("#master").focus();',
		changesOpen,
	);
	const changesCursorDown = branch.indexOf(
		'await page.keyboard.press("j");',
		changesOpen,
	);
	const selectedChangeRead = branch.indexOf(
		"const selectedChange = await selected().getAttribute",
		changesOpen,
	);
	const selectedChangeEnter = branch.indexOf(
		'await page.keyboard.press("Enter");',
		changesOpen,
	);
	assert.ok(
		changesOpen >= 0 &&
			changesCursorFocus > changesOpen &&
			changesCursorDown > changesCursorFocus &&
			selectedChangeRead > changesCursorDown &&
			selectedChangeEnter > selectedChangeRead,
		"the focused Changes journey must establish its local cursor before reading and opening the selected Change",
	);
	const parallelSection = branch.slice(sectionStarts[2], sectionStarts[3]);
	assert.match(
		parallelSection,
		/`changes\?limit=100&order=change_id_asc&topology=parallel_current&q=\$\{encodeURIComponent\(parallel\.change\)\}`/,
		"parallel-current exact history must keep its filtered limit=100 route",
	);
	const pollSection = branch.slice(sectionStarts[3], sectionStarts[4]);
	assert.match(
		pollSection,
		/PROFILE_SUPERSESSION_OBSERVATION_MAX_OPPORTUNITIES\s*=\s*3/,
		"poll supersession must cap natural opportunities inside one invocation",
	);
	assert.match(
		pollSection,
		/profileSupersessionArm:\s*"required"/,
		"poll supersession must explicitly arm only its Changes-to-Timeline open",
	);
	assert.doesNotMatch(
		pollSection,
		/waitForTimeout|route\.abort|intercept|retry/i,
		"poll supersession must use natural opportunities without delay, interception, or invocation retry",
	);
	assert.match(
		pollSection,
		/profileSupersessionObserved[\s\S]*Shakedown poll supersession request accounting/,
		"the fourth section must prove one exact admitted supersession",
	);
	const replaceStateSection = branch.slice(sectionStarts[4], resultIndex);
	assert.match(replaceStateSection, /sourceQuery = "uncommitted poll draft"/);
	assert.match(
		replaceStateSection,
		/page\.route\(profilePattern, holdNextProfile, \{ times: 1 \}\)/,
	);
	assert.match(replaceStateSection, /abortCaller: "route-generation"/);
	assert.match(replaceStateSection, /isAdmissibleClientSupersessionFailure/);
	assert.match(branch, /return focusedShakedownResult/);
	assert.match(
		shell,
		/\.sections == \[\s*\{name: "Shakedown retained Timeline return", status: "passed", failureCount: 0\},\s*\{name: "Shakedown Changes terminal return", status: "passed", failureCount: 0\},\s*\{name: "Shakedown parallel-current exact history", status: "passed", failureCount: 0\},\s*\{name: "Shakedown poll supersession request accounting", status: "passed", failureCount: 0\},\s*\{name: "Shakedown replace-state poll supersession", status: "passed", failureCount: 0\}\s*\]/,
		"the shell must pin the exact ordered passing-section array",
	);
	assert.match(
		shell,
		/shakedown-return-destinations[\s\S]*\.sectionCount == 5[\s\S]*\.screenshotCount == 5/,
		"the shell must special-case the aggregate report contract",
	);
	assert.match(
		shell,
		/shakedown-return-destinations[\s\S]*screenshot_count[^\n]*-eq 5/,
		"the shell must independently require five PNG files",
	);
	assert.match(
		shell,
		/expected_screenshot_names="\$\(printf '%s\\n' \\\n\s*'shakedown-changes-terminal-return\.png' \\\n\s*'shakedown-parallel-current-exact-history\.png' \\\n\s*'shakedown-poll-supersession-request-accounting\.png' \\\n\s*'shakedown-replace-state-poll-supersession\.png' \\\n\s*'shakedown-retained-timeline-return\.png'\)"[\s\S]*\[ "\$screenshot_names" = "\$expected_screenshot_names" \]/,
		"the shell must pin and compare the exact sorted PNG-name set",
	);
	assert.match(readme, /five independent diagnostics sections/);
	for (const screenshot of screenshots) {
		assert.match(readme, new RegExp(`${screenshot}\\.png`));
	}
	assert.match(
		browser,
		/config\.mode !== "shakedown-exact-history-focus"[\s\S]*config\.mode !== "shakedown-return-destinations"/,
		"the semantic mode must be a member of the closed browser set",
	);
	assert.doesNotMatch(
		shell,
		/--(?:section|shakedown-section|mode)[= )]/,
		"the semantic mode must not expose a generic selector",
	);
	assert.equal(flag, `--${mode}`);
});

test("exact readiness requires the requested route and accepted reading body", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const start = source.indexOf("function isAcceptedExactReadingInPage(");
	const end = source.indexOf("\n\tconst ", start);
	assert.notEqual(start, -1, "missing semantic exact-reading predicate");
	assert.ok(end > start, "missing semantic exact-reading predicate boundary");
	const classify = new Function(
		`${source.slice(start, end)}\nreturn isAcceptedExactReadingInPage;`,
	)();
	const route =
		"changes/change%3Asha256%3Aaa/revisions/rev%3Asha256%3Abb?artifactHash=sha256%3Acc";
	const expectedHash = `#/${route}`;
	const acceptedDetail = {
		dataset: { changeReadingKey: `${route}:sha256:projection` },
		textContent: "Exact Revision Matrix fact",
		querySelector: (selector) =>
			selector === ":scope > h2" ? { textContent: "Exact Revision" } : null,
	};
	const originalDocument = globalThis.document;
	const originalLocation = globalThis.location;
	const documentFor = (detail) => ({
		querySelector: (selector) => {
			if (selector === "#detail-body") return detail;
			if (selector === "#stat-hash") return { textContent: "sha256:stamp" };
			if (selector === "#master h1") return {};
			if (selector === "#master") return { textContent: "Changes" };
			return null;
		},
	});
	try {
		globalThis.location = { hash: expectedHash };
		globalThis.document = documentFor(acceptedDetail);
		assert.deepEqual(classify({ expectedHash, expectedRoute: route }), {
			state: "ready",
		});
		assert.equal(
			classify({
				expectedHash,
				expectedRoute: route,
				priorKeys: { reading: acceptedDetail.dataset.changeReadingKey },
				reload: false,
			}),
			false,
			"a retained key is not a replacement reading for ordinary exact navigation",
		);
		assert.deepEqual(
			classify({
				expectedHash,
				expectedRoute: route,
				priorKeys: { reading: acceptedDetail.dataset.changeReadingKey },
				reload: true,
			}),
			{ state: "ready" },
			"a deliberate reload may accept the same route-bound reading key",
		);
		const resourceRoute = `${route.replace("?", "/resource?")}`;
		globalThis.location = { hash: `#/${resourceRoute}` };
		globalThis.document = documentFor({
			dataset: { changeReadingKey: `${resourceRoute}:sha256:projection` },
			textContent: "Authoritative captured diff available",
			querySelector: (selector) =>
				selector === ":scope > h2"
					? { textContent: "Authoritative captured diff" }
					: null,
		});
		assert.deepEqual(
			classify({
				expectedHash: `#/${resourceRoute}`,
				expectedRoute: resourceRoute,
			}),
			{ state: "ready" },
			"accepted exact resource bodies use the same semantic readiness contract",
		);

		globalThis.location = { hash: expectedHash };
		globalThis.document = documentFor(null);
		assert.equal(
			classify({ expectedHash, expectedRoute: route }),
			false,
			"a matching hash without a reading is not ready",
		);
		globalThis.document = documentFor({
			...acceptedDetail,
			textContent: "Loading exact Revision…",
			querySelector: () => null,
		});
		assert.equal(
			classify({ expectedHash, expectedRoute: route }),
			false,
			"a loading presentation is not ready",
		);
		globalThis.document = documentFor({
			...acceptedDetail,
			querySelector: () => null,
		});
		assert.equal(
			classify({ expectedHash, expectedRoute: route }),
			false,
			"a merely changed reading key without accepted body is not ready",
		);
		globalThis.document = documentFor({
			...acceptedDetail,
			dataset: {
				changeReadingKey: "changes/other:sha256:projection",
			},
		});
		assert.equal(
			classify({ expectedHash, expectedRoute: route }),
			false,
			"an accepted body for another exact route is not ready",
		);
	} finally {
		if (originalDocument === undefined) delete globalThis.document;
		else globalThis.document = originalDocument;
		if (originalLocation === undefined) delete globalThis.location;
		else globalThis.location = originalLocation;
	}
	assert.match(
		source,
		/page\.waitForFunction\(isAcceptedExactReadingInPage,[\s\S]*expectedRoute:/,
		"the generic exact open path must use semantic readiness",
	);
});

test("empty ready L2 recovery is explicit, authenticated, and retained before browser readiness", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const retry = source.indexOf("retry_empty_ready_l2() {");
	const emptyStart = source.indexOf(
		'start_reader_state_server "empty-ready-l2" "$reader_empty_l2_repo"',
	);
	const retryCall = source.indexOf("retry_empty_ready_l2", emptyStart);
	const l0Start = source.indexOf(
		'start_reader_state_server "l0" "$reader_l0_repo"',
	);
	assert.ok(retry >= 0, "missing empty-ready-l2 retry helper");
	assert.ok(
		emptyStart >= 0 && retryCall > emptyStart && l0Start > retryCall,
		"empty-ready-l2 must recover before another reader fixture starts",
	);
	const helper = source.slice(retry, emptyStart);
	assert.match(
		helper,
		/-X POST[\s\\]+-H "Authorization: Bearer \$token"[\s\\]+"\$base_url\/api\/derived-access\/retry"/,
	);
	assert.match(helper, /browser-empty-ready-l2-retry\.json/);
	assert.match(helper, /browser-empty-ready-l2-ready\.json/);
	assert.match(
		source,
		/logs\/browser-empty-ready-l2-retry\.json[\s\\]+logs\/browser-empty-ready-l2-ready\.json/,
		"completion must require both retained recovery records",
	);
	assert.match(
		helper,
		/healthy_detached_status "\$ready_tmp" current[\s\S]*completed_detached_retry/,
		"the ready record must wait for the explicit rebuild completion",
	);
});

test("browser servers force active derived access and retain the primary current-state witness", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const ambientGuard = source.indexOf(
		"POINTBREAK_DERIVED_ACCESS must be unset or sqlite-wal-bodyless-v1",
	);
	const readerLaunch = source.indexOf(
		'POINTBREAK_DERIVED_ACCESS=sqlite-wal-bodyless-v1 \\\n    POINTBREAK_HOME="$reader_state_home"',
	);
	const primaryLaunch = source.indexOf(
		'POINTBREAK_DERIVED_ACCESS=sqlite-wal-bodyless-v1 \\\n  POINTBREAK_HOME="$pointbreak_home"',
	);
	const primaryStartup = source.indexOf('>"$log_dir/inspect-startup.json"');
	const primaryStatus = source.indexOf(
		"retain_primary_derived_access_status",
		primaryStartup,
	);
	const browserConfig = source.indexOf('browser_config="$(jq -cn');
	assert.ok(ambientGuard >= 0, "missing ambient derived-access guard");
	assert.ok(
		readerLaunch > ambientGuard,
		"reader servers must force active access",
	);
	assert.ok(
		primaryLaunch > ambientGuard,
		"primary server must force active access",
	);
	assert.ok(
		primaryStatus > primaryStartup && browserConfig > primaryStatus,
		"the primary status witness must be retained before browser configuration",
	);
	assert.match(
		source,
		/logs\/browser-primary-derived-access-status\.json/,
		"completion must require the retained primary status",
	);
	assert.match(
		source,
		/primaryDerivedAccessStatus: \$primaryDerivedAccess\[0\]/,
		"the completion candidate must bind the typed status document",
	);
});

test("reports failures from independently recoverable sections together", async () => {
	const diagnostics = createBrowserDiagnostics({ context });

	await diagnostics.section("Timeline", async () => {
		diagnostics.expect(
			false,
			"Timeline chronology",
			"newest-first label was absent",
			{
				expected: "Newest first",
				actual: "Oldest first",
			},
		);
	});
	await diagnostics.section("Changes", async () => {
		diagnostics.expect(false, "Change ordering", "card order drifted", {
			expected: ["change:a", "change:b"],
			actual: ["change:b", "change:a"],
		});
	});

	const report = diagnostics.report();
	assert.equal(report.failures.length, 2);
	assert.deepEqual(
		report.failures.map((failure) => failure.section),
		["Timeline", "Changes"],
	);
	assert.deepEqual(report.failures[0], {
		kind: "assertion",
		section: "Timeline",
		label: "Timeline chronology",
		detail: "newest-first label was absent",
		expected: "Newest first",
		actual: "Oldest first",
		route: context().route,
		viewport: context().viewport,
		screenshot: context().screenshot,
		log: context().log,
	});
	assert.match(report.text, /Timeline.*Timeline chronology/s);
	assert.match(report.text, /Changes.*Change ordering/s);
});

test("production-style checks retain semantic expected and observed values", async () => {
	const diagnostics = createBrowserDiagnostics({ context });

	await diagnostics.section("Timeline", async () => {
		diagnostics.expect(
			false,
			"bounded Timeline window",
			"expected 1-79 live events, observed 0",
		);
	});

	const [failure] = diagnostics.report().failures;
	assert.deepEqual(failure.expected, {
		condition: "bounded Timeline window",
		outcome: "satisfied",
	});
	assert.deepEqual(failure.actual, {
		condition: "bounded Timeline window",
		outcome: "failed",
		detail: "expected 1-79 live events, observed 0",
	});
});

test("explicit null and undefined comparison values remain diagnostic evidence", async () => {
	const diagnostics = createBrowserDiagnostics({ context });

	await diagnostics.section("Exact Revision", async () => {
		diagnostics.expect(false, "exact route", "exact identity was absent", {
			expected: null,
			actual: undefined,
		});
	});

	const [failure] = diagnostics.report().failures;
	assert.equal(failure.expected, null);
	assert.deepEqual(failure.actual, { valueType: "undefined" });
	assert.deepEqual(JSON.parse(JSON.stringify(failure)), failure);
});

test("non-finite numeric observations remain diagnostic evidence on the JSON wire", async () => {
	const diagnostics = createBrowserDiagnostics({ context });

	await diagnostics.section("Timeline", async () => {
		diagnostics.expect(false, "recorded event count", "count was unavailable", {
			expected: Number.POSITIVE_INFINITY,
			actual: {
				metrics: {
					svgWidth: Number.NaN,
					heights: [Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY],
				},
				optional: undefined,
			},
		});
	});

	const [failure] = diagnostics.report().failures;
	assert.deepEqual(failure.expected, {
		valueType: "number",
		value: "Infinity",
	});
	assert.deepEqual(failure.actual, {
		metrics: {
			svgWidth: { valueType: "number", value: "NaN" },
			heights: [
				{ valueType: "number", value: "Infinity" },
				{ valueType: "number", value: "-Infinity" },
			],
		},
		optional: { valueType: "undefined" },
	});
	assert.deepEqual(JSON.parse(JSON.stringify(failure)), failure);
});

test("stops only an invalid section and continues later independent setup", async () => {
	const diagnostics = createBrowserDiagnostics({ context });
	const visited = [];

	await diagnostics.section("Timeline", {
		setup: async () => {
			visited.push("Timeline setup");
			throw new Error("exact event transition never settled");
		},
		run: async () => {
			visited.push("Timeline body");
		},
	});
	await diagnostics.section("Attention", {
		setup: async () => {
			visited.push("Attention setup");
		},
		run: async () => {
			visited.push("Attention body");
			diagnostics.expect(false, "Attention guidance", "reason was absent");
		},
	});

	assert.deepEqual(visited, [
		"Timeline setup",
		"Attention setup",
		"Attention body",
	]);
	const report = diagnostics.report();
	assert.deepEqual(report.sections, [
		{ name: "Timeline", status: "stopped", failureCount: 1 },
		{ name: "Attention", status: "failed", failureCount: 1 },
	]);
	assert.equal(report.failures[0].kind, "section");
	assert.match(
		report.failures[0].detail,
		/exact event transition never settled/,
	);
});

test("a failed prerequisite stops its section without duplicating diagnostics", async () => {
	const diagnostics = createBrowserDiagnostics({ context });
	const visited = [];

	await diagnostics.section("Exact Revision", async () => {
		diagnostics.requireCondition(
			false,
			"exact Revision authority",
			"exact Change membership was absent",
			{ expected: "one exact member", actual: null },
		);
		visited.push("dependent transition");
	});
	await diagnostics.section("Timeline", async () => {
		visited.push("independent section");
	});

	const report = diagnostics.report();
	assert.deepEqual(visited, ["independent section"]);
	assert.equal(report.failures.length, 1);
	assert.deepEqual(
		{
			kind: report.failures[0].kind,
			label: report.failures[0].label,
			expected: report.failures[0].expected,
			actual: report.failures[0].actual,
		},
		{
			kind: "assertion",
			label: "exact Revision authority",
			expected: "one exact member",
			actual: null,
		},
	);
	assert.deepEqual(report.sections, [
		{ name: "Exact Revision", status: "stopped", failureCount: 1 },
		{ name: "Timeline", status: "passed", failureCount: 0 },
	]);
});

test("globally invalid browser state skips every later section", async () => {
	const diagnostics = createBrowserDiagnostics({ context });
	let laterSetupRan = false;

	await diagnostics.section("Timeline", async () => {
		diagnostics.abort("primary Inspector connection was lost", {
			expected: "authenticated primary Inspector remains available",
			actual: "net::ERR_CONNECTION_REFUSED",
		});
	});
	await diagnostics.section("Changes", {
		setup: async () => {
			laterSetupRan = true;
		},
		run: async () => {},
	});

	const report = diagnostics.report();
	assert.equal(laterSetupRan, false);
	assert.equal(report.globalInvalid, true);
	assert.equal(report.failures[0].kind, "fatal");
	assert.deepEqual(report.sections, [
		{ name: "Timeline", status: "stopped", failureCount: 1 },
		{ name: "Changes", status: "skipped", failureCount: 0 },
	]);
});

test("refuses successful completion whenever any assertion failed", async () => {
	const diagnostics = createBrowserDiagnostics({ context });
	let completionPublished = false;

	await diagnostics.section("Changes", async () => {
		diagnostics.expect(false, "bounded cards", "saw 101 cards", {
			expected: "at most 100",
			actual: 101,
		});
	});

	assert.throws(
		() => {
			const completion = diagnostics.complete({ screenshotCount: 7 });
			completionPublished = completion.status === "passed";
		},
		(error) => {
			assert.ok(error instanceof BrowserDiagnosticFailure);
			assert.equal(error.report.failures.length, 1);
			assert.match(error.message, /bounded cards/);
			return true;
		},
	);
	assert.equal(completionPublished, false);
});

test("returns a serializable failed result while completion remains green-only", async () => {
	const diagnostics = createBrowserDiagnostics({ context });

	await diagnostics.section("Timeline", async () => {
		diagnostics.expect(
			false,
			"chronological order",
			"newest event was not first",
			{
				expected: "newest first",
				actual: "oldest first",
			},
		);
	});
	await diagnostics.section("Changes", async () => {
		diagnostics.expect(true, "change cards", "change cards were absent");
	});

	const result = diagnostics.result({ screenshotCount: 4 });
	assert.deepEqual(result, {
		schema: "pointbreak.change-inspector-browser-report",
		version: 1,
		status: "failed",
		assertionCount: 2,
		screenshotCount: 4,
		sectionCount: 2,
		globalInvalid: false,
		sections: [
			{ name: "Timeline", status: "failed", failureCount: 1 },
			{ name: "Changes", status: "passed", failureCount: 0 },
		],
		failures: diagnostics.report().failures,
	});
	assert.deepEqual(JSON.parse(JSON.stringify(result)), result);
	assert.throws(
		() => diagnostics.complete({ screenshotCount: 4 }),
		BrowserDiagnosticFailure,
	);
});

test("returns a compact passing completion only after every section succeeds", async () => {
	const diagnostics = createBrowserDiagnostics({ context });

	await diagnostics.section("Reader readiness", async () => {
		diagnostics.expect(true, "ready L2", "reader did not start");
	});
	await diagnostics.section("Timeline", async () => {
		diagnostics.expect(true, "event rows", "no events rendered");
	});

	assert.deepEqual(diagnostics.complete({ screenshotCount: 3 }), {
		schema: "pointbreak.change-inspector-browser-report",
		version: 1,
		status: "passed",
		assertionCount: 2,
		screenshotCount: 3,
		sectionCount: 2,
		globalInvalid: false,
		sections: [
			{ name: "Reader readiness", status: "passed", failureCount: 0 },
			{ name: "Timeline", status: "passed", failureCount: 0 },
		],
		failures: [],
	});
});

test("rendered browser program logs and returns failed diagnostics normally", async () => {
	let source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	for (const [marker, replacement] of [
		[
			"__POINTBREAK_BROWSER_DIAGNOSTIC_FAILURE__",
			BrowserDiagnosticFailure.toString(),
		],
		["__POINTBREAK_BROWSER_DIAGNOSTICS__", createBrowserDiagnostics.toString()],
		["__POINTBREAK_CHANGE_BROWSER_CONFIG__", "{}"],
	]) {
		assert.ok(source.includes(marker), `missing browser marker ${marker}`);
		source = source.replace(marker, replacement);
	}

	assert.equal(
		typeof new Function(`return (${source}\n)`)(),
		"function",
		"rendered browser program remains executable by the runner",
	);
	assert.match(
		source,
		/const completion = diagnostics\.result\(\{ screenshotCount: screenshots \}\);/,
		"the browser program obtains failed and passing reports from diagnostics",
	);
	assert.match(
		source,
		/console\.log\(`POINTBREAK_BROWSER_RESULT=\$\{JSON\.stringify\(completion\)\}`\);\s*return completion;/,
		"the logged browser report is returned to the runner",
	);
	const completionTransport = source.slice(
		source.lastIndexOf(
			"const completion = diagnostics.result({ screenshotCount: screenshots });",
		),
	);
	assert.doesNotMatch(
		completionTransport,
		/throw new BrowserDiagnosticFailure\(/,
		"a failed browser report returns normally after logging",
	);
});

test("reduced-motion evidence waits for a semantically painted retained Changes surface", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const start = source.indexOf(
		'await diagnostics.section("Polling retention and reduced motion"',
	);
	const end = source.indexOf(
		'await diagnostics.section("Browser runtime"',
		start,
	);
	assert.notEqual(start, -1, "missing reduced-motion browser section");
	assert.notEqual(
		end,
		-1,
		"reduced-motion section must precede Browser runtime",
	);
	const section = source.slice(start, end);

	const pollWait = section.indexOf("await page.waitForTimeout(3500);");
	const retainedCardAssertion = section.indexOf(
		"locator('.unit-card[data-browser-retention=\"same-generation\"]')",
	);
	const semanticPaintWait = section.indexOf(
		"const semanticChangeSurface = await page.waitForFunction",
	);
	const screenshot = section.indexOf(
		'await screenshot("wide-reduced-motion");',
	);
	assert.ok(
		pollWait >= 0,
		"reduced-motion evidence must observe a poll interval",
	);
	assert.ok(
		retainedCardAssertion > pollWait,
		"the same-generation DOM-retention assertion must remain after polling",
	);
	assert.ok(
		semanticPaintWait > retainedCardAssertion,
		"the screenshot must wait for semantic Change paint after retaining the card node",
	);
	assert.ok(
		screenshot > semanticPaintWait,
		"the reduced-motion screenshot must follow the semantic Change-paint wait",
	);
	assert.match(
		section.slice(semanticPaintWait, screenshot),
		/#master[\s\S]*data-change-list-key[\s\S]*\.unit-card\[data-change-id\][\s\S]*change-card-primary/,
		"semantic paint must require a live Changes generation, exact Change identity, and a primary review action",
	);
});

test("fact-graph evidence checks painted labels against server-sized node frames", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const start = source.indexOf(
		'await diagnostics.section("Fact relationship graph"',
	);
	const end = source.indexOf(
		'await diagnostics.section("Annotated diff"',
		start,
	);
	assert.notEqual(start, -1, "missing fact relationship graph section");
	assert.notEqual(end, -1, "fact graph section must precede annotated diff");
	const section = source.slice(start, end);
	assert.match(
		section,
		/nodeLabelGeometry:[\s\S]*?getBBox\(\)[\s\S]*?clippedFactGraphLabels[\s\S]*?!Number\.isFinite\(node\.frameWidth\)[\s\S]*?node\.frameWidth <= 0[\s\S]*?node\.labelWidth <= 0[\s\S]*?node\.labelLeft < node\.frameLeft[\s\S]*?node\.labelRight > node\.frameRight/,
		"browser evidence must refuse a fact label painted outside its server-sized frame",
	);
});

test("Change-graph evidence checks painted labels against server-sized node frames", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const start = source.indexOf(
		'await diagnostics.section("Change relationship graph"',
	);
	const end = source.indexOf(
		'await diagnostics.section("Fact relationship graph"',
		start,
	);
	assert.notEqual(start, -1, "missing Change relationship graph section");
	assert.notEqual(end, -1, "Change graph section must precede fact graph");
	const section = source.slice(start, end);
	assert.match(
		section,
		/nodeLabelGeometry:[\s\S]*?getBBox\(\)[\s\S]*?clippedChangeGraphLabels[\s\S]*?!Number\.isFinite\(node\.frameWidth\)[\s\S]*?node\.frameWidth <= 0[\s\S]*?node\.labelWidth <= 0[\s\S]*?node\.labelLeft < node\.frameLeft[\s\S]*?node\.labelRight > node\.frameRight/,
		"browser evidence must refuse a Change graph label painted outside its server-sized frame",
	);
});

test("annotated-diff focus assertions wait for routed hydration and active focus", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const helperStart = source.indexOf("const waitForRoutedDiffFocus =");
	const sectionStart = source.indexOf(
		'await diagnostics.section("Annotated diff"',
	);
	const sectionEnd = source.indexOf(
		'await diagnostics.section("Exact detail and reading"',
		sectionStart,
	);
	assert.notEqual(helperStart, -1, "missing routed diff focus wait helper");
	assert.notEqual(sectionStart, -1, "missing annotated diff section");
	assert.notEqual(
		sectionEnd,
		-1,
		"annotated diff section must precede exact reading",
	);
	const helper = source.slice(
		helperStart,
		source.indexOf("\n\tconst ", helperStart + 1),
	);
	assert.match(
		helper,
		/#diff-page:not\(\.hidden\)[\s\S]*getClientRects\(\)\.length > 0[\s\S]*dataset\.exactFocus === "true"[\s\S]*document\.activeElement === target/,
		"focus readiness must require a visible diff, the exact-focus marker, and active DOM focus",
	);
	const section = source.slice(sectionStart, sectionEnd);
	const fileRouteWait = section.indexOf(
		'new URLSearchParams(location.hash.split("?", 2)[1] ?? "").get(\n\t\t\t\t\t\t"file"',
	);
	const fileFocusWait = section.indexOf(
		'await waitForRoutedDiffFocus("file", diffFilePaths[0]);',
	);
	const fileAssertion = section.indexOf("const focusedDiffFile = await page");
	assert.ok(
		fileRouteWait >= 0 &&
			fileFocusWait > fileRouteWait &&
			fileAssertion > fileFocusWait,
		"file focus must wait for hydrated routed focus after the route assertion",
	);
	const factRouteWait = section.indexOf(
		'new URLSearchParams(location.hash.split("?", 2)[1] ?? "").get(\n\t\t\t\t\t\t"fact"',
		fileAssertion,
	);
	const factFocusWait = section.indexOf(
		'await waitForRoutedDiffFocus("fact", firstDiffFact);',
	);
	const factAssertion = section.indexOf("const focusedDiffFact = await page");
	assert.ok(
		factRouteWait >= 0 &&
			factFocusWait > factRouteWait &&
			factAssertion > factFocusWait,
		"fact focus must wait for hydrated routed focus after the route assertion",
	);
});

test("Timeline event widen waits for the complete split-pane transition", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const narrowDetailScreenshot = source.indexOf(
		'await screenshot("narrow-timeline-event-detail");',
	);
	assert.notEqual(
		narrowDetailScreenshot,
		-1,
		"missing narrow Timeline event detail checkpoint",
	);
	const postWidenWaitStart = source.indexOf(
		"await page.waitForFunction(",
		narrowDetailScreenshot,
	);
	const postWidenAssertion = source.indexOf(
		'"Timeline event widen",',
		postWidenWaitStart,
	);
	assert.ok(
		postWidenWaitStart > narrowDetailScreenshot,
		"missing post-widen wait",
	);
	assert.ok(
		postWidenAssertion > postWidenWaitStart,
		"missing post-widen diagnostic assertion",
	);
	const wait = source.slice(postWidenWaitStart, postWidenAssertion);
	assert.match(
		wait,
		/getComputedStyle\(document\.querySelector\("#detail-back"\)\)\.display ===\s*"none"/,
		"post-widen readiness must require the wide CSS state",
	);
	assert.match(
		wait,
		/exactAction !== null[\s\S]*document\.activeElement === exactAction/,
		"post-widen readiness must retain exact-action focus",
	);
	assert.match(
		wait,
		/\["#topbar", "#toolbar", "#master-rail", "#master", "\.divider"\]\.every\([\s\S]*?document\.querySelector\(selector\)\?\.inert === false/,
		"post-widen readiness must wait for every ordinary split-pane surface to become non-inert",
	);
});

test("append-window Changes and Attention exemptions accept only the exact primary stale and unstable tuples", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const start = source.indexOf(
		"function isDeliberateChangeProjectionTransition(",
	);
	const end = source.indexOf("\n\tconst responseInspections", start);
	assert.notEqual(start, -1, "missing Change projection transition classifier");
	assert.ok(end > start, "missing classifier boundary");
	const classify = new Function(
		`${source.slice(start, end)}\nreturn isDeliberateChangeProjectionTransition;`,
	)();
	const baseUrl = "http://127.0.0.1:4173";
	const typed = {
		url: `${baseUrl}/api/v2/changes?limit=100`,
		status: 503,
		body: {
			schema: "pointbreak.inspect-change-projection-error",
			version: 1,
			code: "projection_unstable",
			retryable: true,
		},
		schema: "pointbreak.inspect-change-projection-error",
		insideAppendWindow: true,
	};
	for (const code of ["projection_stale", "projection_unstable"]) {
		const allowed = { ...typed, body: { ...typed.body, code } };
		assert.equal(classify(allowed, baseUrl), true, code);
		assert.equal(
			classify(
				{ ...allowed, url: `${baseUrl}/api/v2/attention?limit=100` },
				baseUrl,
			),
			true,
			code,
		);
		for (const rejected of [
			{ ...allowed, insideAppendWindow: false },
			{ ...allowed, status: 409 },
			{ ...allowed, url: `${baseUrl}/api/v2/profile` },
			{ ...allowed, url: `${baseUrl}/api/v2/changes-extra` },
			{ ...allowed, url: `${baseUrl}/api/v2/changes/` },
			{ ...allowed, url: `${baseUrl}.example/api/v2/changes` },
			{ ...allowed, url: "http://127.0.0.1:4999/api/v2/changes" },
			{ ...allowed, schema: "pointbreak.inspect-reader-profile" },
			{
				...allowed,
				body: {
					...allowed.body,
					schema: "pointbreak.inspect-reader-profile",
				},
			},
			{
				...allowed,
				body: { ...allowed.body, code: "projection_rebuild_required" },
			},
			{ ...allowed, body: { ...allowed.body, version: 2 } },
			{ ...allowed, body: { ...allowed.body, retryable: false } },
		]) {
			assert.equal(classify(rejected, baseUrl), false, JSON.stringify(rejected));
		}
	}
	const responseCapture = source.slice(
		source.indexOf('page.on("response"'),
		source.indexOf("\n\n\tconst layouts", source.indexOf('page.on("response"')),
	);
	for (const retained of [
		/response\.url\(\)/,
		/response\.status\(\)/,
		/response\.text\(\)/,
		/schema:/,
		/body,/,
	]) {
		assert.match(
			responseCapture,
			retained,
			"503 response evidence must retain URL, status, body, and schema",
		);
	}
	const runtimeAccounting = source.slice(
		source.indexOf("await settleResponseInspections();"),
		source.indexOf('await diagnostics.section("Browser runtime"'),
	);
	assert.match(
		runtimeAccounting,
		/error\.text !== genericServiceUnavailable[\s\S]*!error\.insideAppendWindow[\s\S]*error\.url === null[\s\S]*transitionResponsesByUrl\.get\(error\.url\)/,
		"generic console errors must consume only same-URL typed transitions observed in the append window",
	);
	assert.match(
		runtimeAccounting,
		/unexpectedServiceUnavailableResponses[\s\S]*!isDeliberateChangeProjectionTransition/,
		"every non-classified 503 response must remain a browser-runtime failure",
	);
});

test("append-window Profile exemption accepts only the exact primary stale and unstable tuples", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const start = source.indexOf(
		"function isDeliberateProfileProjectionTransition(",
	);
	const end = source.indexOf("\n\tconst responseInspections", start);
	assert.notEqual(
		start,
		-1,
		"missing profile projection transition classifier",
	);
	assert.ok(end > start, "missing profile classifier boundary");
	const classify = new Function(
		`${source.slice(start, end)}\nreturn isDeliberateProfileProjectionTransition;`,
	)();
	const baseUrl = "http://127.0.0.1:4173";
	const typed = {
		url: `${baseUrl}/api/v2/profile`,
		status: 503,
		body: {
			schema: "pointbreak.inspect-change-projection-error",
			version: 1,
			code: "projection_stale",
			retryable: true,
		},
		schema: "pointbreak.inspect-change-projection-error",
		insideAppendWindow: true,
	};
	for (const code of ["projection_stale", "projection_unstable"]) {
		const allowed = { ...typed, body: { ...typed.body, code } };
		assert.equal(classify(allowed, baseUrl), true, code);
		for (const rejected of [
			{ ...allowed, insideAppendWindow: false },
			{ ...allowed, status: 409 },
			{ ...allowed, url: `${baseUrl}/api/v2/changes` },
			{ ...allowed, url: `${baseUrl}/api/v2/profile/extra` },
			{ ...allowed, url: `${baseUrl}.example/api/v2/profile` },
			{ ...allowed, url: "http://127.0.0.1:4999/api/v2/profile" },
			{ ...allowed, schema: "pointbreak.inspect-reader-profile" },
			{
				...allowed,
				body: {
					...allowed.body,
					schema: "pointbreak.inspect-reader-profile",
				},
			},
			{ ...allowed, body: { ...allowed.body, version: 2 } },
			{
				...allowed,
				body: { ...allowed.body, code: "projection_rebuild_required" },
			},
			{ ...allowed, body: { ...allowed.body, retryable: false } },
		]) {
			assert.equal(classify(rejected, baseUrl), false, JSON.stringify(rejected));
		}
	}
	const runtimeAccounting = source.slice(
		source.indexOf("await settleResponseInspections();"),
		source.indexOf('await diagnostics.section("Browser runtime"'),
	);
	assert.match(
		runtimeAccounting,
		/isDeliberateChangeProjectionTransition[\s\S]*isDeliberateProfileProjectionTransition/,
		"runtime accounting must admit both closed typed transition classes",
	);
});

test("append-window transition admission is closed over the Timeline poll request set", async () => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const classifierStart = source.indexOf(
		"function isDeliberateChangeProjectionTransition(",
	);
	const classifierEnd = source.indexOf(
		"\n\tconst responseInspections",
		classifierStart,
	);
	const runtimeStart = source.indexOf(
		"\tconst deliberateTransitionResponses =",
		source.indexOf("await settleResponseInspections();"),
	);
	const runtimeEnd = source.indexOf(
		"\n\tconst requestHealth = requestHealthSnapshot();",
		runtimeStart,
	);
	assert.notEqual(classifierStart, -1, "missing classifier region");
	assert.ok(classifierEnd > classifierStart, "missing classifier boundary");
	assert.ok(runtimeStart > classifierEnd, "missing runtime accounting region");
	assert.ok(runtimeEnd > runtimeStart, "missing runtime accounting boundary");

	const harness = new Function(`
${source.slice(classifierStart, classifierEnd)}
const hasHistoryClassifier =
	typeof isDeliberateHistoryProjectionTransition === "function";
return {
	classify(record, primaryBaseUrl) {
		return (
			isDeliberateChangeProjectionTransition(record, primaryBaseUrl) ||
			isDeliberateProfileProjectionTransition(record, primaryBaseUrl) ||
			(hasHistoryClassifier &&
				isDeliberateHistoryProjectionTransition(record, primaryBaseUrl))
		);
	},
	account(serviceUnavailableResponses, consoleErrors, primaryBaseUrl) {
		const config = { server: { baseUrl: primaryBaseUrl } };
${source.slice(runtimeStart, runtimeEnd)}
		return {
			unexpectedConsoleErrors,
			unexpectedServiceUnavailableResponses,
		};
	},
};
`)();
	const baseUrl = "http://127.0.0.1:4173";
	const schema = "pointbreak.inspect-change-projection-error";
	const genericServiceUnavailable =
		"Failed to load resource: the server responded with a status of 503 (Service Unavailable)";
	const typed = (url, code = "projection_stale") => ({
		url,
		status: 503,
		body: { schema, version: 1, code, retryable: true },
		schema,
		insideAppendWindow: true,
	});
	const consoleFor = (record, overrides = {}) => ({
		text: genericServiceUnavailable,
		url: record.url,
		insideAppendWindow: true,
		...overrides,
	});
	const endpoints = [
		["Profile", `${baseUrl}/api/v2/profile`],
		["Changes", `${baseUrl}/api/v2/changes?limit=100`],
		["Attention", `${baseUrl}/api/v2/attention?limit=100`],
		["History", `${baseUrl}/api/v2/history?limit=100&order=desc`],
	];
	const allowed = [];
	for (const [family, url] of endpoints) {
		for (const code of ["projection_stale", "projection_unstable"]) {
			const record = typed(url, code);
			assert.equal(harness.classify(record, baseUrl), true, `${family}:${code}`);
			allowed.push(record);
		}
	}
	for (const code of ["projection_stale", "projection_unstable"]) {
		assert.equal(
			harness.classify(typed(`${baseUrl}/api/v2/history`, code), baseUrl),
			true,
			`History without query:${code}`,
		);
	}

	const complete = harness.account(
		allowed,
		allowed.map((record) => consoleFor(record)),
		baseUrl,
	);
	assert.deepEqual(complete.unexpectedConsoleErrors, []);
	assert.deepEqual(complete.unexpectedServiceUnavailableResponses, []);

	const history = typed(
		`${baseUrl}/api/v2/history?limit=100&order=desc`,
		"projection_unstable",
	);
	const oneFieldNegatives = [
		["outside window", { ...history, insideAppendWindow: false }],
		["wrong status", { ...history, status: 409 }],
		["route suffix", { ...history, url: `${baseUrl}/api/v2/history/` }],
		["route extension", { ...history, url: `${baseUrl}/api/v2/history-extra` }],
		["legacy route", { ...history, url: `${baseUrl}/api/history` }],
		["lookalike origin", { ...history, url: `${baseUrl}.example/api/v2/history` }],
		[
			"secondary origin",
			{ ...history, url: "http://127.0.0.1:4999/api/v2/history" },
		],
		["wrong outer schema", { ...history, schema: "pointbreak.inspect-event-history-error" }],
		[
			"wrong body schema",
			{
				...history,
				body: { ...history.body, schema: "pointbreak.inspect-event-history-error" },
			},
		],
		[
			"wrong version",
			{ ...history, body: { ...history.body, version: 2 } },
		],
		[
			"nonretryable",
			{ ...history, body: { ...history.body, retryable: false } },
		],
		[
			"outside code pair",
			{
				...history,
				body: { ...history.body, code: "projection_rebuild_required" },
			},
		],
		["invalid body", { ...history, body: null }],
	];
	for (const [label, rejected] of oneFieldNegatives) {
		assert.equal(harness.classify(rejected, baseUrl), false, label);
		const accounted = harness.account(
			[rejected],
			[consoleFor(rejected)],
			baseUrl,
		);
		assert.equal(
			accounted.unexpectedServiceUnavailableResponses.length,
			1,
			`${label}:response`,
		);
		assert.equal(
			accounted.unexpectedConsoleErrors.length,
			1,
			`${label}:console`,
		);
	}

	for (const [label, rejected] of [
		[
			"inactive moving journal",
			{
				...history,
				schema: "pointbreak.inspect-event-history-error",
				body: {
					schema: "pointbreak.inspect-event-history-error",
					version: 1,
					code: "moving_journal",
					retryable: true,
				},
			},
		],
		[
			"stale continuation",
			{
				...history,
				status: 409,
				body: { ...history.body, code: "stale_projection", retryable: false },
			},
		],
		[
			"exact member route",
			{ ...history, url: `${baseUrl}/api/v2/changes/change%3Asha256%3A01` },
		],
		[
			"Profile query",
			{ ...history, url: `${baseUrl}/api/v2/profile?limit=100` },
		],
	]) {
		assert.equal(harness.classify(rejected, baseUrl), false, label);
	}

	const duplicate = harness.account(
		[history, { ...history }],
		[consoleFor(history), consoleFor(history)],
		baseUrl,
	);
	assert.deepEqual(duplicate.unexpectedConsoleErrors, []);
	assert.deepEqual(duplicate.unexpectedServiceUnavailableResponses, []);
	const extraConsole = harness.account(
		[history],
		[consoleFor(history), consoleFor(history)],
		baseUrl,
	);
	assert.equal(extraConsole.unexpectedConsoleErrors.length, 1);
	assert.deepEqual(extraConsole.unexpectedServiceUnavailableResponses, []);
	const crossUrl = harness.account(
		[history],
		[
			consoleFor(history, {
				url: `${baseUrl}/api/v2/changes?limit=100`,
			}),
		],
		baseUrl,
	);
	assert.equal(crossUrl.unexpectedConsoleErrors.length, 1);
	assert.deepEqual(crossUrl.unexpectedServiceUnavailableResponses, []);
	const nonGeneric = harness.account(
		[history],
		[consoleFor(history, { text: "another browser error" })],
		baseUrl,
	);
	assert.equal(nonGeneric.unexpectedConsoleErrors.length, 1);
	assert.deepEqual(nonGeneric.unexpectedServiceUnavailableResponses, []);
});

test("an aggregate failure cannot publish a passing completion manifest", async () => {
	const root = await mkdtemp(join(tmpdir(), "pointbreak-browser-diagnostics-"));
	const candidatePath = join(root, ".manifest.json.tmp");
	const manifestPath = join(root, "manifest.json");
	const candidate = {
		gate: "change-inspector-browser-verify",
		status: "passed",
	};
	await writeFile(candidatePath, `${JSON.stringify(candidate)}\n`);

	await assert.rejects(
		publishPassingManifest({
			candidatePath,
			manifestPath,
			browserResult: {
				schema: "pointbreak.change-inspector-browser-report",
				version: 1,
				status: "passed",
				assertionCount: 2,
				screenshotCount: 1,
				sectionCount: 2,
				globalInvalid: false,
				sections: [
					{ name: "Timeline", status: "failed", failureCount: 1 },
					{ name: "Changes", status: "passed", failureCount: 0 },
				],
				failures: [{ section: "Timeline", label: "chronology" }],
			},
		}),
		/recorded 1 browser diagnostic failure/,
	);
	await assert.rejects(readFile(manifestPath), /ENOENT/);

	const passingResult = {
		schema: "pointbreak.change-inspector-browser-report",
		version: 1,
		status: "passed",
		assertionCount: 2,
		screenshotCount: 1,
		sectionCount: 2,
		globalInvalid: false,
		sections: [
			{ name: "Timeline", status: "passed", failureCount: 0 },
			{ name: "Changes", status: "passed", failureCount: 0 },
		],
		failures: [],
	};
	await assert.rejects(
		publishPassingManifest({
			candidatePath,
			manifestPath,
			browserResult: passingResult,
		}),
		/manifest candidate omitted assertionCount or screenshotCount/,
	);
	await writeFile(
		candidatePath,
		`${JSON.stringify({ ...candidate, assertionCount: 3, screenshotCount: 1 })}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath,
			manifestPath,
			browserResult: passingResult,
		}),
		/assertionCount 3 did not match browser result 2/,
	);
	const passingCandidate = {
		...candidate,
		assertionCount: passingResult.assertionCount,
		screenshotCount: passingResult.screenshotCount,
		primaryDerivedAccessStatus: currentDerivedAccessStatus,
		primaryDerivedAccessEpoch: 1,
		evidenceInventory: [],
	};
	await mkdir(join(root, "browser-artifacts"), { recursive: true });
	await mkdir(join(root, "logs"), { recursive: true });
	const retainedFiles = new Map([
		["browser-artifacts/wide-timeline.png", "wide PNG bytes"],
		["logs/browser-gate.log", "browser gate log bytes"],
		[
			"logs/browser-primary-derived-access-status.json",
			`${JSON.stringify(currentDerivedAccessStatus)}\n`,
		],
		["logs/browser-program.mjs", "browser program bytes"],
		["logs/browser-result.json", '{"status":"passed"}\n'],
	]);
	for (const [path, bytes] of retainedFiles) {
		await writeFile(join(root, path), bytes);
	}
	passingCandidate.evidenceInventory = [...retainedFiles.entries()]
		.map(([path, bytes]) => ({
			path,
			sha256: createHash("sha256").update(bytes).digest("hex"),
		}))
		.sort((left, right) => left.path.localeCompare(right.path));
	await writeFile(candidatePath, `${JSON.stringify(passingCandidate)}\n`);
	await publishPassingManifest({
		candidatePath,
		manifestPath,
		browserResult: passingResult,
		evidenceRoot: root,
	});
	assert.deepEqual(
		JSON.parse(await readFile(manifestPath, "utf8")),
		passingCandidate,
	);
});

test("derived Change diagnostics are inadmissible to browser completion publication", async () => {
	const root = await mkdtemp(join(tmpdir(), "pointbreak-browser-boundary-"));
	const candidatePath = join(root, ".renamed-candidate.json.tmp");
	const manifestPath = join(root, "manifest.json");
	const passingResult = {
		schema: "pointbreak.change-inspector-browser-report",
		version: 1,
		status: "passed",
		assertionCount: 0,
		screenshotCount: 0,
		sectionCount: 1,
		globalInvalid: false,
		sections: [{ name: "Timeline", status: "passed", failureCount: 0 }],
		failures: [],
	};

	for (const schema of [
		"pointbreak.derived-change-diagnostic-report.v1",
		"pointbreak.derived-change-diagnostic-fragment.v1",
		"pointbreak.derived-change-diagnostic-collection.v1",
	]) {
		await assert.rejects(
			publishPassingManifest({
				candidatePath,
				manifestPath,
				browserResult: { ...passingResult, schema },
				evidenceRoot: root,
			}),
			/derived Change diagnostic.*never browser completion evidence/,
		);
		await writeFile(
			candidatePath,
			`${JSON.stringify({
				schema,
				gate: "change-inspector-browser-verify",
				status: "passed",
				assertionCount: 0,
				screenshotCount: 0,
			})}\n`,
		);
		await assert.rejects(
			publishPassingManifest({
				candidatePath,
				manifestPath,
				browserResult: passingResult,
				evidenceRoot: root,
			}),
			/derived Change diagnostic.*never browser completion evidence/,
		);
	}

	await assert.rejects(
		publishPassingManifest({
			candidatePath: join(root, "derived-change-diagnostic-report.json"),
			manifestPath,
			browserResult: passingResult,
			evidenceRoot: root,
		}),
		/derived Change diagnostic.*never browser completion evidence/,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath,
			manifestPath,
			browserResult: passingResult,
			evidenceRoot: join(root, "derived-change-diagnostic", "browser"),
		}),
		/derived Change diagnostic.*never browser completion evidence/,
	);

	await writeFile(
		candidatePath,
		`${JSON.stringify({
			gate: "change-inspector-browser-verify",
			status: "passed",
			assertionCount: 0,
			screenshotCount: 0,
			evidenceInventory: [],
		})}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath,
			manifestPath,
			browserResult: passingResult,
			browserResultPath: join(
				root,
				"derived-change-diagnostic",
				"browser-result.json",
			),
			evidenceRoot: root,
		}),
		/derived Change diagnostic.*never browser completion evidence/,
	);

	await writeFile(
		candidatePath,
		`${JSON.stringify({
			gate: "change-inspector-browser-verify",
			status: "passed",
			assertionCount: 0,
			screenshotCount: 0,
			evidenceInventory: [
				{
					path: "logs/derived-change-diagnostic/payload.json",
					sha256: "0".repeat(64),
				},
			],
		})}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath,
			manifestPath,
			browserResult: passingResult,
			evidenceRoot: root,
		}),
		/derived Change diagnostic.*never browser completion evidence/,
	);

	const inventoryRoot = await mkdtemp(
		join(tmpdir(), "pointbreak-browser-inventory-boundary-"),
	);
	await mkdir(join(inventoryRoot, "browser-artifacts"));
	await mkdir(join(inventoryRoot, "logs"));
	const diagnosticBytes = `${JSON.stringify({
		schema: "pointbreak.derived-change-diagnostic-collection.v1",
		cases: [],
	})}\n`;
	const retainedFiles = new Map([
		["logs/browser-gate.log", "browser gate log bytes"],
		[
			"logs/browser-primary-derived-access-status.json",
			`${JSON.stringify(currentDerivedAccessStatus)}\n`,
		],
		["logs/browser-program.mjs", "browser program bytes"],
		["logs/browser-result.json", diagnosticBytes],
	]);
	for (const [path, bytes] of retainedFiles) {
		await writeFile(join(inventoryRoot, path), bytes);
	}
	const inventoryCandidate = {
		gate: "change-inspector-browser-verify",
		status: "passed",
		assertionCount: 0,
		screenshotCount: 0,
		primaryDerivedAccessStatus: currentDerivedAccessStatus,
		primaryDerivedAccessEpoch: 1,
		evidenceInventory: [...retainedFiles.entries()]
			.map(([path, bytes]) => ({
				path,
				sha256: createHash("sha256").update(bytes).digest("hex"),
			}))
			.sort((left, right) => left.path.localeCompare(right.path)),
	};
	const inventoryCandidatePath = join(inventoryRoot, ".candidate.json.tmp");
	const inventoryManifestPath = join(inventoryRoot, "manifest.json");
	await writeFile(
		inventoryCandidatePath,
		`${JSON.stringify(inventoryCandidate)}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath: inventoryCandidatePath,
			manifestPath: inventoryManifestPath,
			browserResult: passingResult,
			evidenceRoot: inventoryRoot,
		}),
		/derived Change diagnostic.*never browser completion evidence/,
	);

	const schemaLessDiagnosticBytes = `${JSON.stringify({
		mode: "--derived-change-read-diagnostic",
		sourceUnchanged: true,
		preflight: [],
		rows: [],
		controls: [],
		storage: [],
	})}\n`;
	await writeFile(
		join(inventoryRoot, "logs", "browser-result.json"),
		schemaLessDiagnosticBytes,
	);
	inventoryCandidate.evidenceInventory = [...retainedFiles.entries()]
		.map(([path, bytes]) => ({
			path,
			sha256: createHash("sha256")
				.update(
					path === "logs/browser-result.json"
						? schemaLessDiagnosticBytes
						: bytes,
				)
				.digest("hex"),
		}))
		.sort((left, right) => left.path.localeCompare(right.path));
	await writeFile(
		inventoryCandidatePath,
		`${JSON.stringify(inventoryCandidate)}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath: inventoryCandidatePath,
			manifestPath: inventoryManifestPath,
			browserResult: passingResult,
			evidenceRoot: inventoryRoot,
		}),
		/derived Change diagnostic.*never browser completion evidence/,
	);
});

test("completion manifests bind a sorted SHA-256 inventory of retained browser evidence", async () => {
	const root = await mkdtemp(join(tmpdir(), "pointbreak-browser-evidence-"));
	const evidenceRoot = join(root, "evidence");
	const artifactDir = join(evidenceRoot, "browser-artifacts");
	const logDir = join(evidenceRoot, "logs");
	await mkdir(artifactDir, { recursive: true });
	await mkdir(logDir, { recursive: true });

	const primaryDerivedAccessStatus = currentDerivedAccessStatus;
	const retainedFiles = new Map([
		["browser-artifacts/narrow-timeline.png", "narrow PNG bytes"],
		["browser-artifacts/wide-timeline.png", "wide PNG bytes"],
		["logs/browser-gate.log", "browser gate log bytes"],
		[
			"logs/browser-primary-derived-access-status.json",
			`${JSON.stringify(primaryDerivedAccessStatus)}\n`,
		],
		["logs/browser-program.mjs", "browser program bytes"],
		["logs/browser-result.json", '{"status":"passed"}\n'],
	]);
	for (const [path, bytes] of retainedFiles) {
		await writeFile(join(evidenceRoot, path), bytes);
	}
	const evidenceInventory = [...retainedFiles.entries()]
		.map(([path, bytes]) => ({
			path,
			sha256: createHash("sha256").update(bytes).digest("hex"),
		}))
		.sort((left, right) => left.path.localeCompare(right.path));
	const browserResult = {
		schema: "pointbreak.change-inspector-browser-report",
		version: 1,
		status: "passed",
		assertionCount: 2,
		screenshotCount: 2,
		sectionCount: 1,
		globalInvalid: false,
		sections: [{ name: "Timeline", status: "passed", failureCount: 0 }],
		failures: [],
	};
	const candidate = {
		gate: "change-inspector-browser-verify",
		status: "passed",
		assertionCount: browserResult.assertionCount,
		screenshotCount: browserResult.screenshotCount,
		primaryDerivedAccessStatus,
		primaryDerivedAccessEpoch: 1,
		evidenceInventory,
	};

	const missingPath = join(root, ".missing-manifest.json.tmp");
	await writeFile(
		missingPath,
		`${JSON.stringify({ ...candidate, evidenceInventory: evidenceInventory.slice(1) })}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath: missingPath,
			manifestPath: join(root, "missing-manifest.json"),
			browserResult,
			evidenceRoot,
		}),
		/retained browser evidence|evidence inventory/i,
	);

	const unsortedPath = join(root, ".unsorted-manifest.json.tmp");
	await writeFile(
		unsortedPath,
		`${JSON.stringify({
			...candidate,
			evidenceInventory: [...evidenceInventory].reverse(),
		})}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath: unsortedPath,
			manifestPath: join(root, "unsorted-manifest.json"),
			browserResult,
			evidenceRoot,
		}),
		/sorted.*evidence inventory|evidence inventory.*sorted/i,
	);

	const tamperedPath = join(root, ".tampered-manifest.json.tmp");
	await writeFile(tamperedPath, `${JSON.stringify(candidate)}\n`);
	await writeFile(
		join(logDir, "browser-gate.log"),
		"tampered browser gate log",
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath: tamperedPath,
			manifestPath: join(root, "tampered-manifest.json"),
			browserResult,
			evidenceRoot,
		}),
		/SHA-256|digest|evidence inventory/i,
	);

	await writeFile(
		join(logDir, "browser-gate.log"),
		retainedFiles.get("logs/browser-gate.log"),
	);

	const inactiveCandidatePath = join(root, ".inactive-manifest.json.tmp");
	await writeFile(
		inactiveCandidatePath,
		`${JSON.stringify({
			...candidate,
			primaryDerivedAccessStatus: {
				...primaryDerivedAccessStatus,
				active: false,
			},
		})}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath: inactiveCandidatePath,
			manifestPath: join(root, "inactive-manifest.json"),
			browserResult,
			evidenceRoot,
		}),
		/primary derived-access status|active\/current/i,
	);

	const mismatchedStatusPath = join(
		root,
		".mismatched-status-manifest.json.tmp",
	);
	await writeFile(
		mismatchedStatusPath,
		`${JSON.stringify({
			...candidate,
			primaryDerivedAccessStatus: {
				...primaryDerivedAccessStatus,
				availability: "stale",
			},
		})}\n`,
	);
	await assert.rejects(
		publishPassingManifest({
			candidatePath: mismatchedStatusPath,
			manifestPath: join(root, "mismatched-status-manifest.json"),
			browserResult,
			evidenceRoot,
		}),
		/primary derived-access status|active\/current|match/i,
	);

	for (const [name, patch, epoch] of [
		["serving-true", { servingCurrent: true }, 1],
		["inactive", { active: false }, 1],
		["stale", { availability: "stale" }, 1],
		[
			"unknown",
			{ child: { ...primaryDerivedAccessStatus.child, state: "unknown" } },
			1,
		],
		[
			"unavailable",
			{ child: { ...primaryDerivedAccessStatus.child, state: "unavailable" } },
			1,
		],
		[
			"pending",
			{
				child: {
					...primaryDerivedAccessStatus.child,
					observationPending: true,
				},
			},
			1,
		],
		[
			"running",
			{
				child: {
					...primaryDerivedAccessStatus.child,
					operation: 3,
					requestId: "a".repeat(32),
				},
			},
			1,
		],
		["wrong-epoch", {}, 2],
	]) {
		const status = { ...primaryDerivedAccessStatus, ...patch };
		const bytes = `${JSON.stringify(status)}\n`;
		const statusPath = "logs/browser-primary-derived-access-status.json";
		await writeFile(join(evidenceRoot, statusPath), bytes);
		const candidatePath = join(root, `.${name}-retained.json.tmp`);
		await writeFile(
			candidatePath,
			JSON.stringify({
				...candidate,
				primaryDerivedAccessStatus: status,
				primaryDerivedAccessEpoch: epoch,
				evidenceInventory: evidenceInventory.map((x) =>
					x.path === statusPath
						? { ...x, sha256: createHash("sha256").update(bytes).digest("hex") }
						: x,
				),
			}),
		);
		await assert.rejects(
			publishPassingManifest({
				candidatePath,
				manifestPath: join(root, `${name}-retained.json`),
				browserResult,
				evidenceRoot,
			}),
			/healthy detached/,
		);
	}
	await writeFile(
		join(logDir, "browser-primary-derived-access-status.json"),
		retainedFiles.get("logs/browser-primary-derived-access-status.json"),
	);

	const validCandidatePath = join(root, ".valid-manifest.json.tmp");
	const validManifestPath = join(root, "valid-manifest.json");
	const validCandidateBytes = `${JSON.stringify(candidate)}\n`;
	await writeFile(validCandidatePath, validCandidateBytes);
	await publishPassingManifest({
		candidatePath: validCandidatePath,
		manifestPath: validManifestPath,
		browserResult,
		evidenceRoot,
	});
	assert.deepEqual(
		JSON.parse(await readFile(validManifestPath, "utf8")),
		candidate,
	);
	assert.equal(await readFile(validManifestPath, "utf8"), validCandidateBytes);

	const duplicateCandidatePath = join(root, ".duplicate-manifest.json.tmp");
	await writeFile(duplicateCandidatePath, `${JSON.stringify(candidate)}\n`);
	const publishedBytes = await readFile(validManifestPath);
	await assert.rejects(
		publishPassingManifest({
			candidatePath: duplicateCandidatePath,
			manifestPath: validManifestPath,
			browserResult,
			evidenceRoot,
		}),
		/already exists/i,
	);
	assert.deepEqual(await readFile(validManifestPath), publishedBytes);
});


test("failed shakedown retains bounded diagnostics without changing exit or cleanup", async () => {
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const rootCleanup = shell.slice(
		shell.indexOf("cleanup_shakedown_root() {"),
		shell.indexOf('\nwhile [ "$#" -gt 0 ]'),
	);
	const cleanup = shell.slice(
		shell.indexOf("cleanup() {"),
		shell.indexOf("\ntrap cleanup EXIT"),
	);
	const parent = await mkdtemp(join(tmpdir(), "browser-failure-selftest-"));
	const report = {
		status: "failed",
		sections: [{ name: "exact", requests: [{ error: "net::ERR_ABORTED" }] }],
		failures: [{ detail: "Bearer secret:a", route: "#/?token=secret%3Aa" }],
		unrelated: { retained: [1, 2, 3] },
	};
	const cases = [
		{ name: "aggregate", closeStatus: 0 },
		{ name: "close-failed", closeStatus: 7 },
		{ name: "root-refused", closeStatus: 0, rootRefused: true },
		{ name: "pre-browser", closeStatus: 0, noReport: true },
		{ name: "missing-startup", closeStatus: 0, noStartup: true },
		{ name: "malformed-startup", closeStatus: 0, malformedStartup: true },
		{ name: "malformed-status", closeStatus: 0, malformedStatus: true },
		{ name: "missing-status", closeStatus: 0, noStatus: true },
		{ name: "huge", closeStatus: 0, huge: true },
		{ name: "recorder-failed", closeStatus: 0, recorderFailed: true },
	];
	try {
		for (const scenario of cases) {
			const { closeStatus, rootRefused = false } = scenario;
			const root = join(
				parent,
				`pointbreak-change-inspector-shakedown.${scenario.name}`,
			);
			const logs = join(root, "logs");
			await mkdir(logs, { recursive: true });
			if (!scenario.noStartup)
				await writeFile(
					join(logs, "inspect-startup.json"),
					scenario.malformedStartup
						? '{"token":"secret:a"'
						: JSON.stringify({ token: "secret:a" }),
				);
			if (!scenario.noReport)
				await writeFile(
					join(root, "report.json"),
					JSON.stringify(
						scenario.huge ? { ...report, padding: "x".repeat(100000) } : report,
					),
				);
			if (!scenario.noStatus)
				await writeFile(
					join(logs, "browser-primary-derived-access-status.json.tmp"),
					scenario.malformedStatus
						? "{broken"
						: JSON.stringify({
								...currentDerivedAccessStatus,
								detail: "secret:a",
								token: "another-secret",
							}),
				);
			await writeFile(
				join(logs, "inspect-server.log"),
				(scenario.huge ? "padding\n".repeat(15000) : "") +
					"Bearer secret:a secret%3Aa secret%3aa\n",
			);
			const child = spawn("bash", [
				"-c",
				`set -euo pipefail
shakedown_parent="$1"; shakedown_root="$2"; log_dir="$2/logs"; browser_result="$2/report.json"
browser_cleanup_enabled=true; background_pids=(); close_status="$3"
diagnostic_stage=primary-detached-status; diagnostic_http=200; diagnostic_status_path="$log_dir/browser-primary-derived-access-status.json.tmp"
run_pw() { return "$close_status"; }
stop_background_process() { :; }
${scenario.recorderFailed ? "node() { return 8; }" : ""}
${rootCleanup}
${cleanup}
trap cleanup EXIT
exit 9`,
				"failure-test",
				rootRefused ? join(parent, "wrong-parent") : parent,
				root,
				String(closeStatus),
			]);
			let output = "";
			for (const stream of [child.stdout, child.stderr])
				stream.on("data", (b) => (output += b));
			assert.equal(
				await new Promise((yes, no) => {
					child.on("error", no);
					child.on("close", yes);
				}),
				9,
			);
			assert.ok(
				!output.includes("secret:a") &&
					!output.includes("secret%3Aa") &&
					!output.includes("secret%3aa") &&
					!output.includes("another-secret"),
				output,
			);
			const rawLines = output.trim().split("\n").filter(Boolean);
			const lines = rawLines.map(JSON.parse);
			const failure = lines.find(
				(x) => x.gate === "change-inspector-browser-failure",
			);
			assert.ok(
				Buffer.byteLength(
					rawLines.find(
						(x) => JSON.parse(x).gate === "change-inspector-browser-failure",
					),
				) +
					1 <=
					65536,
			);
			if (scenario.recorderFailed) assert.equal(failure.retention, "failed");
			else {
				assert.equal(failure.diagnostics.stage, "primary-detached-status");
				assert.equal(failure.diagnostics.http, "200");
				if (
					scenario.noReport ||
					scenario.noStartup ||
					scenario.malformedStartup ||
					scenario.huge
				)
					assert.equal(failure.report, null);
				else
					assert.deepEqual(
						failure.report,
						JSON.parse(
							JSON.stringify(report)
								.replaceAll("secret:a", "REDACTED")
								.replaceAll("secret%3Aa", "REDACTED"),
						),
					);
				if (scenario.noStartup || scenario.malformedStartup) {
					assert.equal(failure.diagnostics.startupIssues.length, 1);
					const tail = failure.diagnostics.tails.find(
						(x) => x.file === "inspect-server.log",
					);
					assert.equal(tail.text, undefined);
					assert.ok(tail.bytes > 0);
					assert.match(tail.sha256, /^[0-9a-f]{64}$/);
					assert.match(tail.reason, /tokens unavailable/);
				} else if (scenario.noStatus)
					assert.equal(failure.diagnostics.status.reason, "missing");
				else if (scenario.malformedStatus)
					assert.equal(failure.diagnostics.status.reason, "invalid JSON");
				else
					assert.equal(
						failure.diagnostics.status.value.child.observationOnly,
						true,
					);
				if (scenario.huge) {
					assert.equal(failure.reportEvidence.truncated, true);
					assert.equal(
						failure.diagnostics.tails.find(
							(x) => x.file === "inspect-server.log",
						).truncated,
						true,
					);
				}
			}
			const outcome = lines.find(
				(x) => x.gate === "change-inspector-browser-cleanup",
			);
			assert.equal(outcome.browserCloseStatus, closeStatus);
			assert.equal(outcome.rootCleanupStatus, rootRefused ? 1 : 0);
			if (rootRefused)
				assert.equal(
					JSON.parse(await readFile(join(root, "report.json"), "utf8")).status,
					"failed",
				);
			else
				await assert.rejects(
					readFile(join(root, "logs", "inspect-server.log")),
					{ code: "ENOENT" },
				);
		}
	} finally {
		await rm(parent, { recursive: true, force: true });
	}
});

test("detached preflight rejects authority, failed children and epoch changes; retry needs completion", async () => {
	const shell = await readFile(
		new URL("./change-inspector-browser-verify.sh", import.meta.url),
		"utf8",
	);
	const helpers = shell.slice(
		shell.indexOf("validate_detached_status() {"),
		shell.indexOf('\nsession="pointbreak-change-browser-$$"'),
	);
	assert.ok(helpers.includes("completed_detached_retry()"));
	const root = await mkdtemp(join(tmpdir(), "detached-status-selftest-"));
	const completed = {
		...currentDerivedAccessStatus,
		child: {
			...currentDerivedAccessStatus.child,
			lastCompletedOperation: 8,
			lastCompletedRequestId: "a".repeat(32),
			lastCompletedKind: "rebuild",
			lastCompletedOutcome: "succeeded",
		},
	};
	const cases = [
		{ name: "healthy", status: currentDerivedAccessStatus, expected: 0 },
		{
			name: "initialized-absent",
			status: { ...currentDerivedAccessStatus, availability: "absent" },
			mode: "initialized",
			expected: 0,
		},
		{
			name: "initialized-unavailable",
			status: { ...currentDerivedAccessStatus, availability: "unavailable" },
			mode: "initialized",
			expected: 11,
		},
		{
			name: "initialized-unknown",
			status: { ...currentDerivedAccessStatus, availability: "unknown" },
			mode: "initialized",
			expected: 11,
		},
		{
			name: "true-authority",
			status: { ...currentDerivedAccessStatus, servingCurrent: true },
			expected: 9,
		},
		{ name: "not-observation", child: { observationOnly: false }, expected: 9 },
		{ name: "unknown", child: { state: "unknown" }, expected: 9 },
		{ name: "unavailable", child: { state: "unavailable" }, expected: 9 },
		{ name: "wrong-epoch", child: { epoch: 2 }, expected: 9 },
		{ name: "zero-epoch", child: { epoch: 0 }, expected: 9 },
		{ name: "pending", child: { observationPending: true }, expected: 11 },
		{
			name: "operation",
			child: { operation: 1, requestId: "b".repeat(32) },
			expected: 11,
		},
		{ name: "retry-completed", status: completed, retry: true, expected: 0 },
		{
			name: "retry-ack-only",
			status: currentDerivedAccessStatus,
			retry: true,
			expected: 11,
		},
		{
			name: "retry-wrong-kind",
			status: {
				...completed,
				child: { ...completed.child, lastCompletedKind: "read" },
			},
			retry: true,
			expected: 11,
		},
		{
			name: "retry-wrong-operation",
			status: {
				...completed,
				child: { ...completed.child, lastCompletedOperation: 9 },
			},
			retry: true,
			expected: 11,
		},
		{
			name: "retry-old-completion",
			status: {
				...completed,
				child: { ...completed.child, lastCompletedOperation: 7 },
			},
			retry: true,
			expected: 11,
		},
		{
			name: "retry-failed",
			status: {
				...completed,
				child: { ...completed.child, lastCompletedOutcome: "failed" },
			},
			retry: true,
			expected: 11,
		},
		{
			name: "retry-wrong-request",
			status: completed,
			retry: true,
			request: "b".repeat(32),
			expected: 11,
		},
	];
	try {
		for (const c of cases) {
			const file = join(root, `${c.name}.json`);
			await writeFile(
				file,
				JSON.stringify(
					c.status ?? {
						...currentDerivedAccessStatus,
						child: { ...currentDerivedAccessStatus.child, ...c.child },
					},
				),
			);
			const child = spawn("bash", [
				"-c",
				`set -euo pipefail
${helpers}
die() { exit 9; }
detached_epoch=1
validate_detached_status "$1"
healthy_detached_status "$1" "${c.mode ?? "current"}" || exit 11
${c.retry ? 'completed_detached_retry "$1" 7 8 "$2" || exit 11' : ""}
`,
				"status-test",
				file,
				c.request ?? "a".repeat(32),
			]);
			let stderr = "";
			child.stderr.on("data", (b) => (stderr += b));
			assert.equal(
				await new Promise((yes, no) => {
					child.on("error", no);
					child.on("close", yes);
				}),
				c.expected,
				`${c.name}: ${stderr}`,
			);
		}
	} finally {
		await rm(root, { recursive: true, force: true });
	}
});

test("parallel history completes destination hydration before Back and Escape", async (t) => {
	const source = await readFile(
		new URL("./change-inspector-browser-verify.mjs", import.meta.url),
		"utf8",
	);
	const section = source.slice(
		source.indexOf(
			'await diagnostics.section("Exact Revision selection and history"',
		),
		source.indexOf('await diagnostics.section("Shared Revision membership"'),
	);
	const start = section.lastIndexOf('await page.keyboard.press("3");');
	const end = section.indexOf("const historyOriginHash", start);
	assert.ok(start >= 0 && end > start);
	const sequence = section.slice(start, end);
	const predicateStart = source.indexOf(
		"function isAcceptedExactReadingInPage(",
	);
	const predicateEnd = source.indexOf(
		"\n\tconst currentRouteMatches",
		predicateStart,
	);
	for (const scenario of ["attention pending", "revision pending", "refused"])
		await t.test(scenario, async () => {
			const refused = scenario === "refused";
			const revisionHash = "#/changes/c/revisions/r?artifactHash=a";
			const state = {
				hash: revisionHash,
				ready: false,
				lens: "changes",
				reading: revisionHash.slice(2) + ":sha256:p",
				text: "Revision",
				heading: "Revision",
			};
			let back = 0,
				escaped = 0,
				disposed = 0;
			const master = {
				get dataset() {
					return { changeListKey: JSON.stringify({ lens: state.lens }) };
				},
				get textContent() {
					return refused && state.lens === "attention"
						? "Reader refused: fixture"
						: "Ready";
				},
			};
			const detail = {
				get dataset() {
					return { changeReadingKey: state.reading };
				},
				get textContent() {
					return state.text;
				},
				querySelector: () => ({ textContent: state.heading }),
			};
			const sandbox = {
				URLSearchParams,
				location: {
					get hash() {
						return state.hash;
					},
				},
				document: {
					querySelector: (selector) =>
						selector === "#master"
							? master
							: selector === "#master h1"
								? state.ready
									? {}
									: null
								: selector === "#stat-hash"
									? { textContent: "sha256:p" }
									: selector === "#detail-body"
										? detail
										: null,
				},
			};
			const page = {
				keyboard: {
					press: async (key) => {
						if (key === "3") {
							state.hash = "#/attention?limit=100";
							state.ready = scenario === "revision pending";
							state.lens = state.ready ? "attention" : "changes";
						}
						if (key === "Escape") {
							assert.equal(
								state.ready,
								true,
								"Escape interrupted returned Revision hydration",
							);
							escaped++;
							state.hash = "#/changes?limit=100";
						}
					},
				},
				goBack: async () => {
					assert.equal(
						state.ready,
						true,
						"Back interrupted Attention hydration",
					);
					back++;
					state.hash = revisionHash;
					state.ready = false;
					state.reading = undefined;
					state.text = "Loading Revision";
					state.heading = "";
				},
				waitForFunction: async (fn, arg) => {
					let value = fn(arg);
					if (!value) {
						await delay(1);
						state.ready = true;
						state.lens = state.hash.startsWith("#/attention")
							? "attention"
							: "changes";
						state.reading = revisionHash.slice(2) + ":sha256:p";
						state.text = "Revision";
						state.heading = "Revision";
						value = fn(arg);
					}
					assert.ok(
						value,
						"destination predicate never accepted its completed view",
					);
					return {
						jsonValue: async () => value,
						dispose: async () => {
							disposed++;
						},
					};
				},
			};
			const run = runInNewContext(
				`(async () => { ${source.slice(predicateStart, predicateEnd)}; ${sequence} })`,
				{
					...sandbox,
					page,
					revisionHash,
					revisionRoute: revisionHash.slice(2),
					hash: async () => state.hash,
					fail: (label, detail) => {
						throw new Error(detail);
					},
					waitForRetainedMasterDestination: async () => ({
						dispose: async () => {
							disposed++;
						},
					}),
				},
			);
			if (refused) {
				await assert.rejects(run(), /Reader refused/);
				assert.equal(back, 0);
				assert.equal(escaped, 0);
			} else {
				await run();
				assert.equal(back, 1);
				assert.equal(escaped, 1);
				assert.ok(disposed >= 2);
			}
		});
});

// Evaluate the literal comparisons used by the full browser program.
async function graphGeometryContract(label, values) {
	const source = await readFile(new URL("./change-inspector-browser-verify.mjs", import.meta.url), "utf8");
	const labelIndex = source.indexOf(`"${label}"`);
	const start = source.lastIndexOf("\n\t\t\tcompare(", labelIndex);
	assert.ok(start >= 0 && labelIndex > start);
	const expression = source.slice(start + "\n\t\t\tcompare(".length, labelIndex).trim().replace(/,$/, "");
	const helpersStart = source.indexOf("\tconst isMeasuredGraphEnd =");
	const helpers = helpersStart < 0 ? "" : source.slice(helpersStart, source.indexOf("\tconst capabilityRedactedHash =", helpersStart));
	return runInNewContext(`(() => { ${helpers}; return (${expression}); })()`, values);
}

test("graph geometry accepts measured fractional endpoints in both full checks", async (t) => {
	for (const [label, change] of [["narrow graph keyboard panning", false], ["narrow Change graph keyboard panning", true]]) {
		await t.test(label, async () => {
			for (const end of [7061.5, 7062, 7063]) {
				const geometry = { clientWidth: 357, scrollWidth: 7419, svgWidth: 7418.640625 };
				assert.equal(await graphGeometryContract(label, change ? {
					narrowChangeGraphGeometry: geometry, changeGraphMaxScroll: 7062, changeGraphEnd: end, changeGraphHome: 0,
				} : { narrowGraphGeometry: geometry, graphEnd: end, graphHome: 0 }), true, `endpoint ${end}`);
			}
		});
	}
});

test("graph geometry rejects broken panning and invalid measurements", async (t) => {
	for (const [label, change] of [["narrow graph keyboard panning", false], ["narrow Change graph keyboard panning", true]]) {
		await t.test(label, async () => {
			for (const [clientWidth, scrollWidth, end, home] of [
				[357, 7419, 0, 0], [357, 7419, -1, 0], [357, 7419, 7060.99, 0],
				[357, 7419, 7063.01, 0], [357, 7419, 7062, 0.5],
				[357, 7419, NaN, 0], [357, 7419, Infinity, 0],
				[0, 0, 0, 0], [-1, -1, 0, 0], [357, 356, -1, 0],
				[Infinity, Infinity, NaN, 0], [357, Infinity, Infinity, 0],
			]) {
				const geometry = {clientWidth, scrollWidth, svgWidth: 7418.640625};
				assert.equal(await graphGeometryContract(label, change ? {
					narrowChangeGraphGeometry: geometry, changeGraphMaxScroll: scrollWidth-clientWidth, changeGraphEnd:end, changeGraphHome:home,
				} : {narrowGraphGeometry:geometry, graphEnd:end, graphHome:home}), false, JSON.stringify({clientWidth,scrollWidth,end,home}));
			}
		});
	}
});

test("graph geometry preserves the Change graph zero-range contract", async () => {
	const values = {narrowChangeGraphGeometry:{clientWidth:357,scrollWidth:357,svgWidth:356.5},changeGraphMaxScroll:0,changeGraphEnd:0,changeGraphHome:0};
	assert.equal(await graphGeometryContract("narrow Change graph keyboard panning", values), true);
	assert.equal(await graphGeometryContract("narrow Change graph keyboard panning", {...values,changeGraphEnd:0.5}), false);
});

test("graph geometry bounds integer to fractional intrinsic-width rounding", async () => {
	for (const [clientWidth, scrollWidth, svgWidth, expected] of [
		[357, 7419, 7419.5, true], [357, 7419, 7420, true], [357, 7419, 7420.01, false],
		[357, 7419, 7418.640625, true], [357, 357, 356.5, true],
		[0, 7419, 7419.5, false], [357, 356, 355, false], [357,7419,0,false],
		[357,Infinity,7419,false], [357,7419,Infinity,false], [357,7419,NaN,false],
	]) assert.equal(await graphGeometryContract("narrow intrinsic Change graph viewport", {narrowChangeGraphGeometry:{clientWidth,scrollWidth,svgWidth}}),expected,JSON.stringify({clientWidth,scrollWidth,svgWidth}));
});
