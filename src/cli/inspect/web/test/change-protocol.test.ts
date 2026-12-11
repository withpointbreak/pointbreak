import { describe, expect, it } from "vitest";
import type {
  ChangeAttentionReason,
  ChangePresentation,
  ChangeSummary,
} from "../src/change-protocol";
import {
  buildChangePageUrl,
  buildEventHistoryUrl,
  CHANGE_READER_DOCUMENTS,
  decodeAuthorityCursorV2,
  decodeChangeDetail,
  decodeChangePage,
  decodeChangeRevisionDetail,
  decodeEventHistory,
  decodeReaderProfile,
  decodeRevisionInterdiff,
  decodeRevisionResource,
  requireCoherentGeneration,
  sameProfileGeneration,
  trimUnicodeWhitespace,
} from "../src/change-protocol";
import { authorityCursor } from "./support/authority";

const documents = CHANGE_READER_DOCUMENTS;

function profile(eventCount = 3) {
  return {
    schema: "pointbreak.inspect-reader-profile",
    version: 1,
    availability: "ready",
    authorityCursor: authorityCursor(eventCount),
    commitGraphStamp: "sha256:commit-graph",
    minimumReaderProfile: "review_change_revision_v1",
    documents,
  };
}

function capturedSnapshot(
  revision: { objectArtifactContentHash: string },
  objectId: string,
) {
  return {
    schema: "pointbreak.review-snapshot",
    version: 1,
    contentHash: revision.objectArtifactContentHash,
    snapshot: {
      review_id: "review:sha256:captured",
      object_id: objectId,
      files: [],
    },
  };
}

function availableResource(
  revision: {
    revisionId: string;
    objectArtifactContentHash: string;
  },
  objectId = "obj:sha256:target",
) {
  return {
    schema: "pointbreak.review-revision-resource",
    version: 1,
    projectionStamp: "sha256:generation",
    resource: { revision, objectId },
    projection: { includeBody: true },
    availability: "available",
    capturedDocumentHash: "sha256:captured",
    capturedDocument: capturedSnapshot(revision, objectId),
    diagnostics: [],
    cacheKey: "sha256:resource",
  };
}

function page(
  schema: "pointbreak.inspect-changes-page" | "pointbreak.inspect-attention",
  stamp = "sha256:generation",
) {
  return {
    schema,
    version: schema === "pointbreak.inspect-changes-page" ? 1 : 2,
    projectionStamp: stamp,
    diagnostics: [],
    next: "opaque-server-token",
    presentations: {
      "change:sha256:a": {
        currentRevisions: [],
        ...(schema === "pointbreak.inspect-attention"
          ? {
              attention: {
                primaryReason: { kind: "no_current_revision" },
                reasons: [{ kind: "no_current_revision" }],
                reasonPresentations: [
                  {
                    cause: { kind: "no_current_revision" },
                    ask: "Establish one exact current Revision.",
                    reason: "No current Revision is available for review.",
                    evidence: "The current Revision set is empty.",
                    nextAction:
                      "Review the Change and establish a current Revision.",
                  },
                ],
              },
            }
          : {}),
      },
    },
    changes: [
      {
        changeId: "change:sha256:a",
        declarationState: "authoritative",
        titleAssertions: [],
        memberCount: 0,
        topology: "initial",
        lifecycle: "in_progress",
        attentionSummary: "in_progress",
        availabilitySummary: "available",
        currentRevisionRefs: [],
        projectionStamp: stamp,
      },
    ],
  };
}

function validEventHistoryValue() {
  return {
    schema: "pointbreak.inspect-event-history",
    version: 1,
    authorityCursor: authorityCursor(1),
    sourceChangeProjectionStamp: "sha256:generation",
    timelineProjectionStamp: "sha256:timeline",
    order: "desc",
    eventCount: 1,
    matchCount: 1,
    offset: 0,
    facets: { validation_check_recorded: 1 },
    completion: {
      eventTypes: ["validation_check_recorded"],
      trackIds: ["author"],
      changeIds: ["change:sha256:one"],
      revisionRefs: [],
      unresolvedRevisionIds: [],
      actorIds: ["actor:author"],
    },
    diagnostics: [],
    queryNotices: [],
    entries: [
      {
        eventId: "evt:sha256:one",
        eventType: "validation_check_recorded",
        occurredAt: "2026-08-08T00:00:00Z",
        payloadHash: "sha256:payload",
        journalId: "journal:sha256:one",
        writer: {
          actorId: "actor:author",
          producer: { name: "pointbreak", version: "0.10.0" },
        },
        verificationStatus: "valid",
        assertionMode: "advisory",
        subject: {
          kind: "review",
          target: { kind: "revision", revisionId: "rev:sha256:one" },
        },
        changeIds: ["change:sha256:one"],
        revisionRefs: [],
        unresolvedRevisionIds: [],
        sourceRef: {
          sourceSystem: "legacy-review-journal",
          sourceId: "event:legacy:one",
        },
        ingest: {
          via: "ingest-events",
          receivedAt: "2026-08-08T00:00:01Z",
        },
        summary: {
          kind: "validation_check_recorded",
          details: {
            validationCheckId: "validation:sha256:one",
            target: { kind: "revision", revisionId: "rev:sha256:one" },
            checkName: "web",
            status: "passed",
            trigger: "manual",
          },
        },
      },
    ],
  };
}

describe("bounded Change protocol", () => {
  it("decodes only the complete closed authority cursor v2 shape", () => {
    const cursor = authorityCursor(3);
    const missingCapabilityHash: Record<string, unknown> = { ...cursor };
    delete missingCapabilityHash.capabilitySetHash;
    expect(decodeAuthorityCursorV2(cursor)).toEqual(cursor);

    for (const invalid of [
      { ...cursor, schema: "pointbreak.authority-cursor.v1" },
      { ...cursor, eventCount: -1 },
      { ...cursor, eventCount: cursor.journalRecordCount + 1 },
      { ...cursor, journalRecordCount: Number.MAX_SAFE_INTEGER + 1 },
      { ...cursor, eventSetHash: "" },
      { ...cursor, journalRecordSetHash: "sha256:abc" },
      {
        ...cursor,
        capabilitySetHash:
          "sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
      },
      missingCapabilityHash,
      { ...cursor, futureGenerationField: "not admitted" },
    ]) {
      expect(() => decodeAuthorityCursorV2(invalid)).toThrow(
        "invalid authority cursor DTO",
      );
    }
  });

  it("constructs and validates the bounded Change-aware Timeline document", () => {
    expect(
      buildEventHistoryUrl({
        q: " Release ",
        type: "validation_check_recorded",
        order: "asc",
      }),
    ).toBe(
      "/api/v2/history?limit=100&q=release&type=validation_check_recorded&order=asc",
    );
    const document = decodeEventHistory(validEventHistoryValue());
    expect(document.entries[0]?.eventId).toBe("evt:sha256:one");
    expect(document.entries[0]?.verificationStatus).toBe("valid");
    expect(document.entries[0]?.sourceRef?.sourceSystem).toBe(
      "legacy-review-journal",
    );
    expect(() =>
      buildEventHistoryUrl({ at: "evt:one", after: "opaque" }),
    ).toThrow("mutually exclusive");
    expect(buildEventHistoryUrl({ q: "é".repeat(128) })).toContain("q=");
    expect(() => buildEventHistoryUrl({ q: "é".repeat(129) })).toThrow(
      "at most 256 bytes",
    );

    const mismatchedCount = structuredClone(validEventHistoryValue());
    mismatchedCount.eventCount = 2;
    expect(() => decodeEventHistory(mismatchedCount)).toThrow(
      "invalid event history DTO",
    );
  });

  it("closes Timeline query and document event types", () => {
    expect(
      buildEventHistoryUrl({
        type: "validation_check_recorded,change_declared",
      }),
    ).toContain("type=change_declared%2Cvalidation_check_recorded");
    expect(() => buildEventHistoryUrl({ type: "foreign_event" })).toThrow(
      "unknown event type",
    );
    expect(() =>
      buildEventHistoryUrl({
        type: "validation_check_recorded,validation_check_recorded",
      }),
    ).toThrow("duplicate event type");

    const unknown = structuredClone(validEventHistoryValue());
    const unknownEvent = unknown.entries[0];
    if (!unknownEvent) throw new Error("fixture needs an event");
    unknownEvent.eventType = "foreign_event";
    expect(() => decodeEventHistory(unknown)).toThrow(
      "invalid event history DTO",
    );

    const mismatch = structuredClone(validEventHistoryValue());
    const mismatchEvent = mismatch.entries[0];
    if (!mismatchEvent) throw new Error("fixture needs an event");
    mismatchEvent.summary.kind = "change_declared";
    expect(() => decodeEventHistory(mismatch)).toThrow(
      "invalid event history DTO",
    );
  });

  it("rejects malformed event attribution and provenance", () => {
    const malformed = [
      (value: ReturnType<typeof validEventHistoryValue>) => {
        const event = value.entries[0];
        if (event) event.writer.actorId = "";
      },
      (value: ReturnType<typeof validEventHistoryValue>) => {
        const event = value.entries[0];
        if (event) event.assertionMode = "inferred";
      },
      (value: ReturnType<typeof validEventHistoryValue>) => {
        const event = value.entries[0];
        if (event) event.subject.kind = "task";
      },
      (value: ReturnType<typeof validEventHistoryValue>) => {
        const event = value.entries[0];
        if (event) event.sourceRef.sourceSystem = "";
      },
      (value: ReturnType<typeof validEventHistoryValue>) => {
        const event = value.entries[0];
        if (event) event.ingest.via = "filesystem-copy";
      },
    ];

    for (const corrupt of malformed) {
      const value = structuredClone(validEventHistoryValue());
      corrupt(value);
      expect(() => decodeEventHistory(value)).toThrow(
        "invalid event history DTO",
      );
    }
  });

  it("decodes page-scoped actor completion and rejects a missing or duplicated set", () => {
    expect(
      decodeEventHistory(structuredClone(validEventHistoryValue())).completion
        .actorIds,
    ).toEqual(["actor:author"]);

    const missing: Record<string, unknown> = structuredClone(
      validEventHistoryValue(),
    );
    delete (missing.completion as Record<string, unknown>).actorIds;
    const duplicated = structuredClone(validEventHistoryValue());
    duplicated.completion.actorIds = ["actor:author", "actor:author"];
    const malformed = structuredClone(validEventHistoryValue()) as Record<
      string,
      unknown
    >;
    (malformed.completion as Record<string, unknown>).actorIds = [7];

    for (const value of [missing, duplicated, malformed]) {
      expect(() => decodeEventHistory(value)).toThrow(
        "invalid event history DTO",
      );
    }
  });

  it("rejects an impossible Timeline loaded range", () => {
    const value = structuredClone(validEventHistoryValue());
    value.matchCount = 0;
    expect(() => decodeEventHistory(value)).toThrow(
      "invalid event history DTO",
    );
  });

  it("constructs canonical bounded URLs with each lens's default order", () => {
    expect(buildChangePageUrl("changes")).toBe(
      "/api/v2/changes?limit=50&order=activity_desc",
    );
    expect(
      buildChangePageUrl("attention", {
        q: "  Release Readiness  ",
        after: "opaque-token",
        limit: 100,
      }),
    ).toBe(
      "/api/v2/attention?limit=100&after=opaque-token&q=release+readiness&order=attention_wait",
    );
  });

  it("decodes bounded pages without reordering server rows and preserves opaque next", () => {
    const decoded = decodeChangePage(page("pointbreak.inspect-changes-page"), {
      lens: "changes",
      bounded: true,
    });

    expect(decoded.changes.map((change) => change.changeId)).toEqual([
      "change:sha256:a",
    ]);
    expect(decoded.next).toBe("opaque-server-token");
  });

  it("preserves optional opaque previous and last capabilities without interpreting them", () => {
    const response = {
      ...page("pointbreak.inspect-changes-page"),
      previous: null,
      last: "opaque.last/capability+with=punctuation",
    };
    const decoded = decodeChangePage(response, {
      lens: "changes",
      bounded: true,
    }) as typeof response;

    expect(decoded.previous).toBeNull();
    expect(decoded.last).toBe("opaque.last/capability+with=punctuation");

    const tailResponse = {
      ...page("pointbreak.inspect-changes-page"),
      previous: "opaque.previous/capability+with=punctuation",
      last: null,
    };
    const tail = decodeChangePage(tailResponse, {
      lens: "changes",
      bounded: true,
    }) as typeof tailResponse;
    expect(tail.previous).toBe("opaque.previous/capability+with=punctuation");
    expect(tail.last).toBeNull();
  });

  it.each([
    "next",
    "previous",
    "last",
  ] as const)("accepts only bounded non-empty strings or null for %s", (field) => {
    for (const value of ["", 3, "x".repeat(4097)]) {
      expect(() =>
        decodeChangePage(
          {
            ...page("pointbreak.inspect-changes-page"),
            [field]: value,
          },
          { lens: "changes", bounded: true },
        ),
      ).toThrow(field);
    }

    const maximum = decodeChangePage(
      {
        ...page("pointbreak.inspect-changes-page"),
        [field]: "x".repeat(4096),
      },
      { lens: "changes", bounded: true },
    ) as unknown as Record<typeof field, string | null>;
    expect(maximum[field]).toHaveLength(4096);

    const absent = page("pointbreak.inspect-changes-page");
    if (field !== "next") delete (absent as Record<string, unknown>)[field];
    expect(() =>
      decodeChangePage(absent, { lens: "changes", bounded: true }),
    ).not.toThrow();
  });

  it("rejects a bounded page that omits its explicit continuation member", () => {
    const response = page("pointbreak.inspect-attention");
    delete (response as { next?: string }).next;

    expect(() =>
      decodeChangePage(response, { lens: "attention", bounded: true }),
    ).toThrow("missing next");
  });

  it("uses the shared Unicode whitespace and lowercase normalization for q", () => {
    expect(
      buildChangePageUrl("changes", { q: "\u00a0RÉSUMÉ\u00a0" }),
    ).toContain("q=r%C3%A9sum%C3%A9");
    expect(trimUnicodeWhitespace("\u0085\u3000RÉSUMÉ\u00a0")).toBe("RÉSUMÉ");
  });

  it("enforces the query byte limit after Unicode lowercase normalization", () => {
    expect(() => buildChangePageUrl("changes", { q: "İ".repeat(100) })).toThrow(
      "at most 256 bytes",
    );
  });

  it("rejects malformed page DTOs and mixed projection stamps before paint", () => {
    expect(() =>
      decodeChangePage(
        { ...page("pointbreak.inspect-changes-page"), next: 3 },
        { lens: "changes", bounded: true },
      ),
    ).toThrow("next");

    const changes = decodeChangePage(page("pointbreak.inspect-changes-page"), {
      lens: "changes",
      bounded: true,
    });
    const attention = decodeChangePage(
      page("pointbreak.inspect-attention", "sha256:other"),
      { lens: "attention", bounded: true },
    );
    expect(() => requireCoherentGeneration(changes, attention)).toThrow(
      "coherent generation",
    );
  });

  it("requires server-ranked Attention reasons and keeps exact reason payloads", () => {
    const response = page("pointbreak.inspect-attention");
    const presentation = response.presentations?.["change:sha256:a"] as
      | ChangePresentation
      | undefined;
    if (!presentation?.attention)
      throw new Error("fixture must include Attention presentation");
    presentation.attention = {
      primaryReason: {
        kind: "unresolved_operative_requests",
        requestIds: ["input-request:sha256:one"],
      },
      reasons: [
        {
          kind: "unresolved_operative_requests",
          requestIds: ["input-request:sha256:one"],
        },
        {
          kind: "current_revisions_need_assessment",
          revisions: [
            {
              revisionId: "rev:sha256:one",
              objectArtifactContentHash: "sha256:artifact-one",
            },
          ],
        },
      ],
      reasonPresentations: [
        {
          cause: {
            kind: "unresolved_operative_requests",
            requestIds: ["input-request:sha256:one"],
          },
          ask: "Respond to the operative request.",
          reason: "An operative request remains unresolved.",
          evidence: "Open request: input-request:sha256:one.",
          nextAction: "Open the Change and respond to the request.",
        },
        {
          cause: {
            kind: "current_revisions_need_assessment",
            revisions: [
              {
                revisionId: "rev:sha256:one",
                objectArtifactContentHash: "sha256:artifact-one",
              },
            ],
          },
          ask: "Assess the current Revision.",
          reason: "Assessment coverage is incomplete.",
          evidence:
            "Unassessed exact Revision rev:sha256:one; artifact sha256:artifact-one.",
          nextAction: "Open the exact Revision and record an assessment.",
        },
      ],
    };

    const decoded = decodeChangePage(response, {
      lens: "attention",
      bounded: true,
    });
    expect(
      decoded.presentations?.["change:sha256:a"]?.attention?.primaryReason,
    ).toEqual({
      kind: "unresolved_operative_requests",
      requestIds: ["input-request:sha256:one"],
    });

    const missingEvidence = page("pointbreak.inspect-attention");
    const incompleteCopy = missingEvidence.presentations?.["change:sha256:a"]
      ?.attention as unknown as {
      reasonPresentations: Array<Record<string, unknown>>;
    };
    delete incompleteCopy.reasonPresentations[0]?.evidence;
    expect(() =>
      decodeChangePage(missingEvidence, {
        lens: "attention",
        bounded: true,
      }),
    ).toThrow("invalid attention Change page DTO");

    const unknownCopyMember = page("pointbreak.inspect-attention");
    const expandedCopy = unknownCopyMember.presentations?.["change:sha256:a"]
      ?.attention as unknown as {
      reasonPresentations: Array<Record<string, unknown>>;
    };
    if (expandedCopy.reasonPresentations[0])
      expandedCopy.reasonPresentations[0].browserSummary = "inferred";
    expect(() =>
      decodeChangePage(unknownCopyMember, {
        lens: "attention",
        bounded: true,
      }),
    ).toThrow("invalid attention Change page DTO");

    const emptyNextAction = page("pointbreak.inspect-attention");
    const emptyCopy = emptyNextAction.presentations?.["change:sha256:a"]
      ?.attention as unknown as {
      reasonPresentations: Array<Record<string, unknown>>;
    };
    if (emptyCopy.reasonPresentations[0])
      emptyCopy.reasonPresentations[0].nextAction = " ";
    expect(() =>
      decodeChangePage(emptyNextAction, {
        lens: "attention",
        bounded: true,
      }),
    ).toThrow("invalid attention Change page DTO");

    const mismatchedCopy = page("pointbreak.inspect-attention");
    const mismatched = mismatchedCopy.presentations?.["change:sha256:a"]
      ?.attention as unknown as {
      reasonPresentations: Array<{ cause: ChangeAttentionReason }>;
    };
    if (mismatched.reasonPresentations[0])
      mismatched.reasonPresentations[0].cause = { kind: "incomplete" };
    expect(() =>
      decodeChangePage(mismatchedCopy, {
        lens: "attention",
        bounded: true,
      }),
    ).toThrow("invalid attention Change page DTO");

    const missing = page("pointbreak.inspect-attention");
    delete missing.presentations?.["change:sha256:a"]?.attention;
    expect(() =>
      decodeChangePage(missing, { lens: "attention", bounded: true }),
    ).toThrow("invalid attention Change page DTO");

    const reprioritized = page("pointbreak.inspect-attention");
    const reprioritizedPresentation = reprioritized.presentations?.[
      "change:sha256:a"
    ] as ChangePresentation | undefined;
    if (!reprioritizedPresentation?.attention)
      throw new Error("fixture must include Attention presentation");
    reprioritizedPresentation.attention.primaryReason = { kind: "incomplete" };
    expect(() =>
      decodeChangePage(reprioritized, {
        lens: "attention",
        bounded: true,
      }),
    ).toThrow("invalid attention Change page DTO");

    const leaked = page("pointbreak.inspect-changes-page");
    const leakedPresentation = leaked.presentations?.["change:sha256:a"] as
      | ChangePresentation
      | undefined;
    if (!leakedPresentation)
      throw new Error("fixture must include Change presentation");
    leakedPresentation.attention = {
      primaryReason: { kind: "incomplete" },
      reasons: [{ kind: "incomplete" }],
      reasonPresentations: [
        {
          cause: { kind: "incomplete" },
          ask: "Complete the Change state.",
          reason: "The Change state is incomplete.",
          evidence: "Lifecycle is incomplete.",
          nextAction: "Review the missing Change records.",
        },
      ],
    };
    expect(() =>
      decodeChangePage(leaked, { lens: "changes", bounded: true }),
    ).toThrow("invalid changes Change page DTO");
  });

  it("accepts the exact enrolled profile and rejects unknown successors", () => {
    const enrolled = decodeReaderProfile({
      ...profile(),
      minimumReaderProfile: "review_change_revision_progress_v1",
    });
    expect(enrolled.minimumReaderProfile).toBe(
      "review_change_revision_progress_v1",
    );
    expect(
      sameProfileGeneration(decodeReaderProfile(profile()), enrolled),
    ).toBe(false);
    for (const minimumReaderProfile of [
      "review_change_revision_progress_v2",
      "review_change_revision_future_v1",
    ]) {
      expect(() =>
        decodeReaderProfile({ ...profile(), minimumReaderProfile }),
      ).toThrow();
    }
  });

  it("requires the postflight capability and freshness profile to be unchanged", () => {
    const initial = decodeReaderProfile(profile());
    expect(sameProfileGeneration(initial, decodeReaderProfile(profile()))).toBe(
      true,
    );
    expect(
      sameProfileGeneration(initial, decodeReaderProfile(profile(4))),
    ).toBe(false);
    expect(
      sameProfileGeneration(
        initial,
        decodeReaderProfile({
          ...profile(),
          commitGraphStamp: "sha256:changed-commit-graph",
        }),
      ),
    ).toBe(false);
    expect(() =>
      decodeReaderProfile({ ...profile(), commitGraphStamp: "" }),
    ).toThrow("commit graph stamp");
    expect(() =>
      decodeReaderProfile({
        ...profile(),
        documents: { ...documents, "pointbreak.inspect-event-history": 1 },
      }),
    ).toThrow("incompatible Inspector reader profile");
  });

  it("rejects rows outside the projected domains, too-large pages, and foreign presentation revisions", () => {
    const invalidDomain = page("pointbreak.inspect-changes-page");
    const invalidDomainRow = invalidDomain.changes[0];
    if (!invalidDomainRow) throw new Error("fixture must include a Change row");
    invalidDomainRow.topology = "derived_in_browser";
    expect(() =>
      decodeChangePage(invalidDomain, { lens: "changes", bounded: true }),
    ).toThrow("invalid changes Change page DTO");

    const tooLarge = page("pointbreak.inspect-changes-page");
    const row = tooLarge.changes[0];
    if (!row) throw new Error("fixture must include a Change row");
    tooLarge.changes = Array.from({ length: 101 }, (_, index) => ({
      ...row,
      changeId: `change:sha256:${index}`,
    }));
    expect(() =>
      decodeChangePage(tooLarge, { lens: "changes", bounded: true }),
    ).toThrow("invalid changes Change page DTO");

    const foreignPresentation = page("pointbreak.inspect-changes-page");
    const presentation = foreignPresentation.presentations?.[
      "change:sha256:a"
    ] as ChangePresentation | undefined;
    if (!presentation) throw new Error("fixture must include a presentation");
    presentation.currentRevisions = [
      {
        revision: {
          revisionId: "rev:sha256:foreign",
          objectArtifactContentHash: "sha256:foreign",
        },
        summarySource: "absent",
      },
    ];
    expect(() =>
      decodeChangePage(foreignPresentation, { lens: "changes", bounded: true }),
    ).toThrow("invalid changes Change page DTO");
  });

  it("rejects unsorted server rows and inconsistent proposal-summary provenance", () => {
    const unsorted = page("pointbreak.inspect-changes-page");
    const row = unsorted.changes[0];
    if (!row) throw new Error("fixture must include a Change row");
    unsorted.changes = [
      { ...row, changeId: "change:sha256:b" },
      { ...row, changeId: "change:sha256:a" },
    ];
    expect(() =>
      decodeChangePage(unsorted, { lens: "changes", bounded: true }),
    ).toThrow("invalid changes Change page DTO");

    const inconsistent = page("pointbreak.inspect-changes-page");
    const presentation = inconsistent.presentations?.["change:sha256:a"] as
      | ChangePresentation
      | undefined;
    if (!presentation) throw new Error("fixture must include a presentation");
    presentation.currentRevisions = [
      {
        revision: {
          revisionId: "rev:sha256:a",
          objectArtifactContentHash: "sha256:a",
        },
        revisionProposalSummary: "present without a source",
        summarySource: "absent",
      },
    ];
    expect(() =>
      decodeChangePage(inconsistent, { lens: "changes", bounded: true }),
    ).toThrow("invalid changes Change page DTO");
  });

  it("requires a complete duplicate-free presentation bijection", () => {
    const missing = page("pointbreak.inspect-changes-page");
    const row = missing.changes[0];
    if (!row) throw new Error("fixture must include a Change row");
    missing.changes.push({ ...row, changeId: "change:sha256:b" });
    expect(() =>
      decodeChangePage(missing, { lens: "changes", bounded: true }),
    ).toThrow("invalid changes Change page DTO");

    const duplicate = page("pointbreak.inspect-changes-page");
    const revision = {
      revisionId: "rev:sha256:a",
      objectArtifactContentHash: "sha256:artifact-a",
    };
    const duplicateRow = (duplicate.changes as ChangeSummary[])[0];
    if (!duplicateRow) throw new Error("fixture must include a Change row");
    duplicateRow.currentRevisionRefs = [revision, revision];
    const duplicatePresentation = duplicate.presentations?.[
      "change:sha256:a"
    ] as ChangePresentation | undefined;
    if (!duplicatePresentation) {
      throw new Error("fixture must include a presentation");
    }
    duplicatePresentation.currentRevisions = [
      { revision, summarySource: "absent" },
      { revision, summarySource: "absent" },
    ];
    expect(() =>
      decodeChangePage(duplicate, { lens: "changes", bounded: true }),
    ).toThrow("invalid changes Change page DTO");
  });

  it("accepts, rejects empty, and tolerates an absent server presentation label", () => {
    const revision = {
      revisionId: "rev:sha256:a",
      objectArtifactContentHash: "sha256:artifact-a",
    };
    const withLabel = (
      label: string | undefined,
      hasMember: boolean,
    ): unknown => {
      const value = page("pointbreak.inspect-changes-page");
      const row = (value.changes as ChangeSummary[])[0];
      if (!row) throw new Error("fixture must include a Change row");
      row.currentRevisionRefs = [revision];
      const presentation = value.presentations?.["change:sha256:a"] as
        | ChangePresentation
        | undefined;
      if (!presentation) throw new Error("fixture must include a presentation");
      presentation.currentRevisions = [
        {
          revision,
          summarySource: "absent",
          ...(hasMember ? { label } : {}),
        } as ChangePresentation["currentRevisions"][number],
      ];
      return value;
    };

    // A server-supplied finished display string is accepted and preserved.
    expect(
      decodeChangePage(withLabel("No summary at capture", true), {
        lens: "changes",
        bounded: true,
      }).presentations?.["change:sha256:a"]?.currentRevisions[0]?.label,
    ).toBe("No summary at capture");

    // An older server that sends no label still decodes.
    expect(() =>
      decodeChangePage(withLabel(undefined, false), {
        lens: "changes",
        bounded: true,
      }),
    ).not.toThrow();

    // An empty label is a malformed presentation, not a valid "no label".
    expect(() =>
      decodeChangePage(withLabel("", true), {
        lens: "changes",
        bounded: true,
      }),
    ).toThrow("invalid changes Change page DTO");
  });

  it("accepts the absent-summary cue only on an absent summary", () => {
    const revision = {
      revisionId: "rev:sha256:a",
      objectArtifactContentHash: "sha256:artifact-a",
    };
    const withEntry = (
      entry: ChangePresentation["currentRevisions"][number],
    ): unknown => {
      const value = page("pointbreak.inspect-changes-page");
      const row = (value.changes as ChangeSummary[])[0];
      if (!row) throw new Error("fixture must include a Change row");
      row.currentRevisionRefs = [revision];
      const presentation = value.presentations?.["change:sha256:a"] as
        | ChangePresentation
        | undefined;
      if (!presentation) throw new Error("fixture must include a presentation");
      presentation.currentRevisions = [entry];
      return value;
    };
    const options = { lens: "changes" as const, bounded: true };

    expect(
      decodeChangePage(
        withEntry({
          revision,
          summarySource: "absent",
          absentSummaryCue: "No summary supplied",
        }),
        options,
      ).presentations?.["change:sha256:a"]?.currentRevisions[0]
        ?.absentSummaryCue,
    ).toBe("No summary supplied");
    // An older server sends no cue.
    expect(() =>
      decodeChangePage(
        withEntry({ revision, summarySource: "absent" }),
        options,
      ),
    ).not.toThrow();
    // A cue beside a supplied summary contradicts the server fold.
    expect(() =>
      decodeChangePage(
        withEntry({
          revision,
          summarySource: "revision_proposal_summary",
          revisionProposalSummary: "Supplied",
          label: "Supplied",
          absentSummaryCue: "No summary supplied",
        }),
        options,
      ),
    ).toThrow("invalid changes Change page DTO");
    // An empty cue is malformed, not a valid "no cue".
    expect(() =>
      decodeChangePage(
        withEntry({ revision, summarySource: "absent", absentSummaryCue: "" }),
        options,
      ),
    ).toThrow("invalid changes Change page DTO");
  });

  it("decodes the detail's optional current-Revision presentation member in exact order", () => {
    const first = {
      revisionId: "rev:sha256:a",
      objectArtifactContentHash: "sha256:artifact-a",
    };
    const second = {
      revisionId: "rev:sha256:b",
      objectArtifactContentHash: "sha256:artifact-b",
    };
    const detail = (currentRevisionPresentations?: unknown) => ({
      schema: "pointbreak.review-change",
      version: 1,
      summary: {
        changeId: "change:sha256:a",
        declarationState: "authoritative",
        titleAssertions: [],
        memberCount: 2,
        topology: "parallel_current",
        lifecycle: "in_progress",
        attentionSummary: "in_progress",
        availabilitySummary: "available",
        currentRevisionRefs: [first, second],
        projectionStamp: "sha256:generation",
      },
      memberRevisions: [
        { revision: first, supportingClaimIds: [] },
        { revision: second, supportingClaimIds: [] },
      ],
      unavailableMemberRevisions: [],
      membershipClaims: [],
      membershipWithdrawals: [],
      relationClaims: [],
      relationWithdrawals: [],
      links: [],
      effectiveSupersedes: [],
      pendingOrConflictingEdges: [],
      currentRevisionRefs: [first, second],
      perCurrentRevisionQualification: [
        { revision: first, qualified: false },
        { revision: second, qualified: false },
      ],
      operativeObligations: [],
      diagnostics: [],
      projectionStamp: "sha256:generation",
      ...(currentRevisionPresentations === undefined
        ? {}
        : { currentRevisionPresentations }),
    });
    const entries = [
      {
        revision: first,
        revisionProposalSummary: "First proposal",
        summarySource: "revision_proposal_summary",
        label: "First proposal",
      },
      {
        revision: second,
        summarySource: "absent",
        absentSummaryCue: "No summary supplied",
      },
    ];

    expect(
      decodeChangeDetail(detail(entries)).currentRevisionPresentations,
    ).toEqual(entries);
    // An older server sends no member; the decoded detail omits it too.
    expect("currentRevisionPresentations" in decodeChangeDetail(detail())).toBe(
      false,
    );
    // Out of order, short, or malformed entries fail closed.
    expect(() => decodeChangeDetail(detail([...entries].reverse()))).toThrow(
      "invalid Change detail DTO",
    );
    expect(() => decodeChangeDetail(detail(entries.slice(0, 1)))).toThrow(
      "invalid Change detail DTO",
    );
    expect(() =>
      decodeChangeDetail(
        detail([entries[0], { ...entries[1], absentSummaryCue: "" }]),
      ),
    ).toThrow("invalid Change detail DTO");
    expect(() => decodeChangeDetail(detail({}))).toThrow(
      "invalid Change detail DTO",
    );
  });

  it("rejects malformed nested Change and exact-Revision DTOs", () => {
    const revision = {
      revisionId: "rev:sha256:a",
      objectArtifactContentHash: "sha256:artifact-a",
    };
    const summary = {
      ...page("pointbreak.inspect-changes-page").changes[0],
      currentRevisionRefs: [revision],
    };
    const changeDetail = {
      schema: "pointbreak.review-change",
      version: 1,
      summary,
      relationClaims: [
        {
          claimId: "claim:one",
          active: true,
          successor: revision,
          predecessor: null,
          supports: [],
          withdrawals: [],
        },
      ],
      diagnostics: [],
      projectionStamp: "sha256:generation",
    };
    expect(() => decodeChangeDetail(changeDetail)).toThrow("Change detail DTO");

    const revisionDetail = {
      schema: "pointbreak.review-change-revision",
      version: 1,
      changeId: "change:sha256:a",
      revision,
      revisionCurrency: "current",
      relationClassification: "current",
      availability: "available",
      factPresentations: [
        {
          factId: "fact:one",
          family: "observation",
          originRevision: null,
          revisionCurrency: "current",
          familyState: "current",
          availability: "available",
        },
      ],
      associations: [],
      diagnostics: [],
      projectionStamp: "sha256:generation",
    };
    expect(() => decodeChangeRevisionDetail(revisionDetail)).toThrow(
      "Revision detail DTO",
    );
    expect(() =>
      decodeRevisionResource({
        schema: "pointbreak.review-revision-resource",
        version: 1,
        resource: { revision: null, objectId: "obj:one" },
        availability: "available",
        diagnostics: [],
      }),
    ).toThrow("resource DTO");
    expect(() =>
      decodeRevisionInterdiff({
        schema: "pointbreak.review-revision-interdiff",
        version: 1,
        interdiff: { from: revision, to: null },
        availability: "unavailable",
        diagnostics: [],
      }),
    ).toThrow("interdiff DTO");
  });

  it("rejects a captured snapshot that is not bound to its exact resource", () => {
    const revision = {
      revisionId: "rev:sha256:target",
      objectArtifactContentHash: "sha256:target-artifact",
    };
    const resource = availableResource(revision);
    expect(decodeRevisionResource(resource).capturedDocument?.contentHash).toBe(
      revision.objectArtifactContentHash,
    );

    const wrongSchema = structuredClone(resource);
    wrongSchema.capturedDocument.schema = "pointbreak.review-revision";
    expect(() => decodeRevisionResource(wrongSchema)).toThrow("resource DTO");

    const wrongHash = structuredClone(resource);
    wrongHash.capturedDocument.contentHash = "sha256:other-artifact";
    expect(() => decodeRevisionResource(wrongHash)).toThrow("resource DTO");

    const wrongObject = structuredClone(resource);
    wrongObject.capturedDocument.snapshot.object_id = "obj:sha256:other";
    expect(() => decodeRevisionResource(wrongObject)).toThrow("resource DTO");
  });

  it("preserves every explicit fact-port carrier on contextual exact Revision detail", () => {
    const revision = {
      revisionId: "rev:sha256:target",
      objectArtifactContentHash: "sha256:target-artifact",
    };
    const origin = {
      revisionId: "rev:sha256:origin",
      objectArtifactContentHash: "sha256:origin-artifact",
    };
    const detail = {
      schema: "pointbreak.review-change-revision",
      version: 1,
      changeId: "change:sha256:one",
      revision,
      membershipSupport: [],
      revisionCurrency: "current",
      relationClassification: "current",
      availability: "available",
      exactRevisionDocument: availableResource(revision),
      factPresentations: [
        {
          factId: "obs:sha256:origin",
          family: "observation",
          originRevision: origin,
          contextChangeId: "change:sha256:one",
          presentedInRevision: revision,
          actorId: "actor:one",
          revisionCurrency: "current",
          familyState: "current",
          availability: "available",
        },
      ],
      factContentPresentations: {
        "obs:sha256:origin": {
          contentType: "text/markdown",
          bodyContentState: "present",
          content: {
            kind: "observation",
            title: "Ported observation",
            body: "Exact contextual body",
          },
        },
      },
      factPorts: [
        {
          portId: "fact-port:sha256:one",
          originRevision: origin,
          originFact: {
            kind: "observation",
            observationId: "obs:sha256:origin",
          },
          targetRevision: revision,
          relation: "carried_open_as",
          rationaleContentHash: "sha256:rationale",
          contextChangeId: "change:sha256:one",
          actorId: "actor:one",
          trackId: "track:review",
          sourceEventIds: ["evt:sha256:one"],
          applicability: "applicable",
          diagnostics: [],
        },
      ],
      associations: [],
      diagnostics: [],
      projectionStamp: "sha256:generation",
    };
    expect(decodeChangeRevisionDetail(detail).factPorts).toEqual(
      detail.factPorts,
    );
    const missingPorts = { ...detail };
    delete (missingPorts as { factPorts?: unknown }).factPorts;
    expect(() => decodeChangeRevisionDetail(missingPorts)).toThrow(
      "Revision detail DTO",
    );
  });

  it("rejects duplicate contextual fact identifiers before content joins", () => {
    const revision = {
      revisionId: "rev:sha256:target",
      objectArtifactContentHash: "sha256:target-artifact",
    };
    const fact = {
      factId: "obs:sha256:one",
      family: "observation",
      originRevision: revision,
      actorId: "actor:one",
      revisionCurrency: "current",
      familyState: "current",
      availability: "available",
    };
    const detail = {
      schema: "pointbreak.review-change-revision",
      version: 1,
      changeId: "change:sha256:one",
      revision,
      membershipSupport: [],
      revisionCurrency: "current",
      relationClassification: "current",
      availability: "available",
      exactRevisionDocument: availableResource(revision),
      factPresentations: [fact, { ...fact }],
      factContentPresentations: {
        [fact.factId]: {
          contentType: "text/plain",
          bodyContentState: "present",
          content: { kind: "observation", title: "One" },
        },
      },
      factPorts: [],
      associations: [],
      diagnostics: [],
      projectionStamp: "sha256:generation",
    };
    expect(() => decodeChangeRevisionDetail(detail)).toThrow(
      "Revision detail DTO",
    );
  });

  it("rejects fabricated or ambiguous applicable fact-port carriers", () => {
    const revision = {
      revisionId: "rev:sha256:target",
      objectArtifactContentHash: "sha256:target-artifact",
    };
    const origin = {
      revisionId: "rev:sha256:origin",
      objectArtifactContentHash: "sha256:origin-artifact",
    };
    const port = {
      portId: "fact-port:sha256:one",
      originRevision: origin,
      originFact: { kind: "observation", observationId: "obs:sha256:origin" },
      targetRevision: revision,
      relation: "carried_open_as",
      actorId: "actor:one",
      trackId: "track:review",
      sourceEventIds: ["evt:sha256:one"],
      applicability: "applicable",
      diagnostics: [],
    };
    const originFact = {
      factId: "obs:sha256:origin",
      family: "observation",
      originRevision: origin,
      presentedInRevision: revision,
      actorId: "actor:one",
      revisionCurrency: "current",
      familyState: "current",
      availability: "available",
    };
    const detail = {
      schema: "pointbreak.review-change-revision",
      version: 1,
      changeId: "change:sha256:one",
      revision,
      membershipSupport: [],
      revisionCurrency: "current",
      relationClassification: "current",
      availability: "available",
      exactRevisionDocument: availableResource(revision),
      factPresentations: [originFact],
      factContentPresentations: {
        [originFact.factId]: {
          contentType: "text/plain",
          bodyContentState: "present",
          content: { kind: "observation", title: "Ported" },
        },
      },
      factPorts: [port],
      associations: [],
      diagnostics: [],
      projectionStamp: "sha256:generation",
    };
    expect(decodeChangeRevisionDetail(detail).factPorts).toEqual([port]);

    const duplicatePort = structuredClone(detail);
    duplicatePort.factPorts.push({ ...port });
    expect(() => decodeChangeRevisionDetail(duplicatePort)).toThrow(
      "Revision detail DTO",
    );

    const emptyCarrier = structuredClone(detail);
    emptyCarrier.factPorts[0].sourceEventIds = [];
    expect(() => decodeChangeRevisionDetail(emptyCarrier)).toThrow(
      "Revision detail DTO",
    );

    const missingTrack = structuredClone(detail);
    const carrier = missingTrack.factPorts[0];
    if (!carrier) throw new Error("fixture needs a fact-port carrier");
    delete (carrier as { trackId?: string }).trackId;
    expect(() => decodeChangeRevisionDetail(missingTrack)).toThrow(
      "Revision detail DTO",
    );

    const missingOrigin = structuredClone(detail);
    missingOrigin.factPresentations = [];
    missingOrigin.factContentPresentations = {};
    expect(() => decodeChangeRevisionDetail(missingOrigin)).toThrow(
      "Revision detail DTO",
    );
  });

  it("decodes only identity-bound Inspector-private revision graphs", () => {
    const predecessor = {
      revisionId: "rev:sha256:predecessor",
      objectArtifactContentHash: "sha256:predecessor-artifact",
    };
    const successor = {
      revisionId: "rev:sha256:successor",
      objectArtifactContentHash: "sha256:successor-artifact",
    };
    const context = {
      revisionId: "rev:sha256:claim-context",
      objectArtifactContentHash: "sha256:claim-context-artifact",
    };
    const revisionNodeId = (revision: typeof predecessor) =>
      `revision:${revision.revisionId}@${revision.objectArtifactContentHash}`;
    const changeId = "change:sha256:graph";
    const pendingClaim = {
      claimId: "claim:sha256:pending",
      changeId,
      successor,
      predecessor: context,
      supports: [],
      withdrawals: [],
      active: true,
      diagnostics: [],
    };
    const graph = {
      nodes: [
        {
          id: revisionNodeId(predecessor),
          revision: predecessor,
          displayLabel: "rev:predecessor",
          x: 0,
          y: 0,
          w: 1,
          h: 1,
          isCurrent: false,
          isMember: true,
          contextAvailability: "available",
          activationRevision: predecessor,
        },
        {
          id: revisionNodeId(successor),
          revision: successor,
          displayLabel: "current · rev:successor",
          x: 2,
          y: 0,
          w: 1,
          h: 1,
          isCurrent: true,
          isMember: true,
          contextAvailability: "available",
          activationRevision: successor,
        },
        {
          id: revisionNodeId(context),
          revision: context,
          displayLabel: "context · rev:claim-context",
          x: 4,
          y: 0,
          w: 1,
          h: 1,
          isCurrent: false,
          isMember: false,
          contextAvailability: "relationship_context_only",
        },
      ],
      effectiveSupersedes: [
        {
          from: revisionNodeId(successor),
          to: revisionNodeId(predecessor),
          successor,
          predecessor,
          path: [
            [2, 0],
            [0, 0],
          ],
        },
      ],
      pendingOrConflictingClaims: [
        {
          claimId: pendingClaim.claimId,
          from: revisionNodeId(successor),
          to: revisionNodeId(context),
          successor,
          predecessor: context,
          path: [
            [2, 0],
            [4, 0],
          ],
          diagnostics: [],
        },
      ],
      bounds: { w: 3, h: 1 },
    };
    const detail = {
      schema: "pointbreak.review-change",
      version: 1,
      summary: {
        changeId,
        declarationState: "authoritative",
        titleAssertions: [],
        memberCount: 2,
        topology: "replacement",
        lifecycle: "in_progress",
        attentionSummary: "in_progress",
        availabilitySummary: "available",
        currentRevisionRefs: [successor],
        projectionStamp: "sha256:generation",
      },
      memberRevisions: [
        { revision: predecessor, supportingClaimIds: [] },
        { revision: successor, supportingClaimIds: [] },
      ],
      unavailableMemberRevisions: [],
      membershipClaims: [],
      membershipWithdrawals: [],
      relationClaims: [],
      relationWithdrawals: [],
      links: [],
      effectiveSupersedes: [[successor, predecessor]],
      pendingOrConflictingEdges: [pendingClaim],
      currentRevisionRefs: [successor],
      perCurrentRevisionQualification: [
        { revision: successor, qualified: true },
      ],
      operativeObligations: [],
      diagnostics: [],
      projectionStamp: "sha256:generation",
      inspectorPresentation: { revisionGraph: graph },
    };
    expect(
      decodeChangeDetail(detail).inspectorPresentation?.revisionGraph,
    ).toEqual(graph);

    const missingDisplayLabel = structuredClone(detail) as unknown as {
      inspectorPresentation: {
        revisionGraph: { nodes: Array<Record<string, unknown>> };
      };
    };
    delete missingDisplayLabel.inspectorPresentation.revisionGraph.nodes[0]
      .displayLabel;
    expect(() => decodeChangeDetail(missingDisplayLabel)).toThrow(
      "Change detail DTO",
    );

    const overlongDisplayLabel = structuredClone(detail);
    overlongDisplayLabel.inspectorPresentation.revisionGraph.nodes[0].displayLabel =
      "x".repeat(257);
    expect(() => decodeChangeDetail(overlongDisplayLabel)).toThrow(
      "Change detail DTO",
    );

    const nonFinite = structuredClone(detail);
    nonFinite.inspectorPresentation.revisionGraph.nodes[0].x = Infinity;
    expect(() => decodeChangeDetail(nonFinite)).toThrow("Change detail DTO");

    const duplicateNode = structuredClone(detail);
    duplicateNode.inspectorPresentation.revisionGraph.nodes.push({
      ...duplicateNode.inspectorPresentation.revisionGraph.nodes[0],
    });
    expect(() => decodeChangeDetail(duplicateNode)).toThrow(
      "Change detail DTO",
    );

    const promotedClaim = structuredClone(detail);
    promotedClaim.inspectorPresentation.revisionGraph.pendingOrConflictingClaims =
      [];
    expect(() => decodeChangeDetail(promotedClaim)).toThrow(
      "Change detail DTO",
    );

    const deadMemberRoute = structuredClone(detail) as unknown as {
      inspectorPresentation: {
        revisionGraph: { nodes: Array<Record<string, unknown>> };
      };
    };
    deadMemberRoute.inspectorPresentation.revisionGraph.nodes[0].contextAvailability =
      "relationship_context_only";
    delete deadMemberRoute.inspectorPresentation.revisionGraph.nodes[0]
      .activationRevision;
    expect(() => decodeChangeDetail(deadMemberRoute)).toThrow(
      "Change detail DTO",
    );
  });

  it("decodes only identity-bound Inspector-private fact relationship graphs", () => {
    const revision = {
      revisionId: "rev:sha256:target",
      objectArtifactContentHash: "sha256:target-artifact",
    };
    const factNodeId = (family: string, factId: string) =>
      `fact:${revision.revisionId}@${revision.objectArtifactContentHash}:${family}:${factId}`;
    const facts = [
      "obs:sha256:new",
      "obs:sha256:old",
      "assessment:sha256:new",
      "assessment:sha256:old",
    ].map((factId) => ({
      factId,
      family: factId.startsWith("obs:") ? "observation" : "assessment",
      originRevision: revision,
      actorId: "actor:one",
      revisionCurrency: "current",
      familyState: "current",
      availability: "available",
      ...(factId === "obs:sha256:new" ? { presentedInRevision: revision } : {}),
    }));
    const port = {
      portId: "fact-port:sha256:one",
      originRevision: revision,
      originFact: { kind: "observation", observationId: "obs:sha256:new" },
      targetRevision: revision,
      relation: "carried_open_as",
      actorId: "actor:one",
      trackId: "track:one",
      sourceEventIds: ["evt:sha256:one"],
      applicability: "applicable",
      diagnostics: [],
    };
    const contextRevision = {
      revisionId: "rev:sha256:port-context",
      objectArtifactContentHash: "sha256:port-context-artifact",
    };
    const contextFactId = "obs:sha256:port-context";
    const contextFactNodeId = `fact:${contextRevision.revisionId}@${contextRevision.objectArtifactContentHash}:observation:${contextFactId}`;
    const conflictedPort = {
      portId: "fact-port:sha256:context",
      originRevision: contextRevision,
      originFact: { kind: "observation", observationId: contextFactId },
      targetRevision: revision,
      relation: "context_only",
      actorId: "actor:one",
      trackId: "track:one",
      sourceEventIds: ["evt:sha256:context"],
      applicability: "conflicted",
      diagnostics: ["origin context is not materialized"],
    };
    const graph = {
      nodes: [
        ...facts.map((fact) => ({
          id: factNodeId(fact.family, fact.factId),
          kind: "fact" as const,
          revision,
          factId: fact.factId,
          family: fact.family,
          displayLabel: `${fact.family} · ${fact.factId}`,
          x: 0,
          y: 0,
          w: 1,
          h: 1,
          contextAvailability: "available" as const,
          activationRevision: revision,
        })),
        {
          id: `revision:${revision.revisionId}@${revision.objectArtifactContentHash}`,
          kind: "revision" as const,
          revision,
          displayLabel: "Revision · rev:one",
          x: 2,
          y: 0,
          w: 1,
          h: 1,
          contextAvailability: "available" as const,
          activationRevision: revision,
        },
        {
          id: contextFactNodeId,
          kind: "fact" as const,
          revision: contextRevision,
          factId: contextFactId,
          family: "observation",
          displayLabel: "observation · obs:port-context",
          x: 4,
          y: 0,
          w: 1,
          h: 1,
          contextAvailability: "relationship_context_only" as const,
        },
      ],
      observationSupersedes: [
        {
          from: factNodeId("observation", "obs:sha256:new"),
          to: factNodeId("observation", "obs:sha256:old"),
          originRevision: revision,
          fromFactId: "obs:sha256:new",
          toFactId: "obs:sha256:old",
          path: [
            [1, 0],
            [0, 0],
          ],
        },
      ],
      assessmentReplaces: [
        {
          from: factNodeId("assessment", "assessment:sha256:new"),
          to: factNodeId("assessment", "assessment:sha256:old"),
          originRevision: revision,
          fromFactId: "assessment:sha256:new",
          toFactId: "assessment:sha256:old",
          path: [
            [1, 0],
            [0, 0],
          ],
        },
      ],
      factPorts: [
        {
          portId: port.portId,
          from: factNodeId("observation", "obs:sha256:new"),
          to: `revision:${revision.revisionId}@${revision.objectArtifactContentHash}`,
          originRevision: revision,
          originFact: port.originFact,
          targetRevision: revision,
          relation: port.relation,
          applicability: port.applicability,
          path: [
            [1, 0],
            [2, 0],
          ],
        },
        {
          portId: conflictedPort.portId,
          from: contextFactNodeId,
          to: `revision:${revision.revisionId}@${revision.objectArtifactContentHash}`,
          originRevision: contextRevision,
          originFact: conflictedPort.originFact,
          targetRevision: revision,
          relation: conflictedPort.relation,
          applicability: conflictedPort.applicability,
          path: [
            [4, 0],
            [2, 0],
          ],
          diagnostics: conflictedPort.diagnostics,
        },
      ],
      bounds: { w: 3, h: 1 },
    };
    const detail = {
      schema: "pointbreak.review-change-revision",
      version: 1,
      changeId: "change:sha256:one",
      revision,
      membershipSupport: [],
      revisionCurrency: "current",
      relationClassification: "current",
      availability: "available",
      exactRevisionDocument: availableResource(revision),
      factPresentations: facts,
      factPorts: [port, conflictedPort],
      associations: [],
      diagnostics: [],
      projectionStamp: "sha256:generation",
      inspectorPresentation: { factGraph: graph },
    };
    expect(
      decodeChangeRevisionDetail(detail).inspectorPresentation?.factGraph,
    ).toEqual(graph);

    const missingDisplayLabel = structuredClone(detail) as unknown as {
      inspectorPresentation: {
        factGraph: { nodes: Array<Record<string, unknown>> };
      };
    };
    delete missingDisplayLabel.inspectorPresentation.factGraph.nodes[0]
      .displayLabel;
    expect(() => decodeChangeRevisionDetail(missingDisplayLabel)).toThrow(
      "Revision detail DTO",
    );

    const invalidObservationFamily = structuredClone(detail);
    invalidObservationFamily.inspectorPresentation.factGraph.observationSupersedes[0].from =
      factNodeId("assessment", "assessment:sha256:new");
    expect(() => decodeChangeRevisionDetail(invalidObservationFamily)).toThrow(
      "Revision detail DTO",
    );

    const danglingPort = structuredClone(detail);
    danglingPort.inspectorPresentation.factGraph.factPorts[0].to =
      "revision:rev:sha256:missing@sha256:missing";
    expect(() => decodeChangeRevisionDetail(danglingPort)).toThrow(
      "Revision detail DTO",
    );

    const deadMaterializedFact = structuredClone(detail) as unknown as {
      inspectorPresentation: {
        factGraph: { nodes: Array<Record<string, unknown>> };
      };
    };
    deadMaterializedFact.inspectorPresentation.factGraph.nodes[0].contextAvailability =
      "relationship_context_only";
    delete deadMaterializedFact.inspectorPresentation.factGraph.nodes[0]
      .activationRevision;
    expect(() => decodeChangeRevisionDetail(deadMaterializedFact)).toThrow(
      "Revision detail DTO",
    );
  });
});

describe("recorded fact relation edges", () => {
  const revision = {
    revisionId: "rev:sha256:target",
    objectArtifactContentHash: "sha256:target-artifact",
  };
  const observation = {
    factId: "obs:sha256:reply",
    family: "observation",
    originRevision: revision,
    actorId: "actor:one",
    revisionCurrency: "current",
    familyState: "current",
    availability: "available",
  };
  const assessment = {
    ...observation,
    factId: "assess:sha256:call",
    family: "assessment",
  };
  const detail = (...factPresentations: Record<string, unknown>[]) => ({
    schema: "pointbreak.review-change-revision",
    version: 1,
    changeId: "change:sha256:one",
    revision,
    membershipSupport: [],
    revisionCurrency: "current",
    relationClassification: "current",
    availability: "available",
    exactRevisionDocument: availableResource(revision),
    factPresentations,
    factPorts: [],
    associations: [],
    diagnostics: [],
    projectionStamp: "sha256:generation",
  });
  const respondsTo = {
    kind: "responds_to",
    fromFactId: "obs:sha256:reply",
    toFactId: "obs:sha256:parent",
  };
  const relates = {
    kind: "relates",
    fromFactId: "assess:sha256:call",
    toFactId: "input-request:sha256:ask",
  };

  it("carries responds-to and relates edges when the facts record them", () => {
    const decoded = decodeChangeRevisionDetail(
      detail(
        { ...observation, relations: [respondsTo] },
        { ...assessment, relations: [relates] },
      ),
    );
    expect(decoded.factPresentations.map((fact) => fact.relations)).toEqual([
      [respondsTo],
      [relates],
    ]);
  });

  it("leaves relations absent when no fact records one", () => {
    const decoded = decodeChangeRevisionDetail(detail(observation, assessment));
    expect(decoded.factPresentations.map((fact) => fact.relations)).toEqual([
      undefined,
      undefined,
    ]);
  });

  it("rejects an edge the carrying fact cannot have recorded", () => {
    for (const invalid of [
      { ...observation, relations: [] },
      { ...observation, relations: respondsTo },
      { ...observation, relations: [{ ...respondsTo, kind: "relates" }] },
      { ...assessment, relations: [{ ...relates, kind: "responds_to" }] },
      {
        ...observation,
        relations: [{ ...respondsTo, fromFactId: "obs:sha256:other" }],
      },
      { ...observation, relations: [{ ...respondsTo, toFactId: "" }] },
      {
        ...observation,
        relations: [{ ...respondsTo, toFactId: "obs:sha256:reply" }],
      },
      { ...observation, relations: [respondsTo, respondsTo] },
      {
        ...observation,
        factId: "validation:sha256:gate",
        family: "validation",
        relations: [{ ...respondsTo, fromFactId: "validation:sha256:gate" }],
      },
    ]) {
      expect(() => decodeChangeRevisionDetail(detail(invalid))).toThrow(
        "Revision detail DTO",
      );
    }
  });
});

// One event-history document whose single entry carries the given summary. The
// decoder cross-validates `facets`, `completion.eventTypes` and the entry's
// `eventType`/`summary.kind`, so all four move together.
function eventHistoryWith(entry: {
  eventType: string;
  details: Record<string, unknown>;
}) {
  const base = validEventHistoryValue();
  return {
    ...base,
    facets: { [entry.eventType]: 1 },
    completion: { ...base.completion, eventTypes: [entry.eventType] },
    entries: [
      {
        ...base.entries[0],
        eventType: entry.eventType,
        summary: { kind: entry.eventType, details: entry.details },
      },
    ],
  };
}

describe("declared event body content types", () => {
  it("carries the declared body content type for prose-bearing Timeline events", () => {
    const document = decodeEventHistory(
      eventHistoryWith({
        eventType: "review_observation_recorded",
        details: {
          observationId: "obs:sha256:one",
          target: { kind: "revision", revisionId: "rev:sha256:one" },
          title: "Readable",
          body: "**Bold** finding",
          bodyContentType: "text/markdown",
        },
      }),
    );
    const summary = document.entries[0].summary;
    expect(summary.kind).toBe("review_observation_recorded");
    if (summary.kind === "review_observation_recorded") {
      expect(summary.details.bodyContentType).toBe("text/markdown");
    }
  });

  it("treats an omitted event content type as plain text", () => {
    const document = decodeEventHistory(
      eventHistoryWith({
        eventType: "review_assessment_recorded",
        details: {
          assessmentId: "assess:sha256:one",
          target: { kind: "revision", revisionId: "rev:sha256:one" },
          assessment: "accepted",
          summary: "plain",
        },
      }),
    );
    const summary = document.entries[0].summary;
    expect(summary.kind).toBe("review_assessment_recorded");
    if (summary.kind === "review_assessment_recorded") {
      expect(summary.details.summaryContentType).toBeUndefined();
    }
  });

  it("rejects an event content type the writer never declares", () => {
    for (const [eventType, details] of [
      [
        "review_observation_recorded",
        {
          observationId: "obs:sha256:one",
          target: { kind: "revision", revisionId: "rev:sha256:one" },
          title: "Readable",
          body: "x",
          bodyContentType: "text/html",
        },
      ],
      [
        "input_request_responded",
        {
          inputRequestResponseId: "input-request-response:sha256:one",
          inputRequestId: "input-request:sha256:one",
          revisionId: "rev:sha256:one",
          outcome: "approved",
          reason: "x",
          reasonContentType: "text/html",
        },
      ],
      [
        "validation_check_recorded",
        {
          validationCheckId: "validation:sha256:one",
          target: { kind: "revision", revisionId: "rev:sha256:one" },
          checkName: "web",
          status: "passed",
          trigger: "manual",
          summary: "x",
          summaryContentType: "application/json",
        },
      ],
    ] as const) {
      expect(() =>
        decodeEventHistory(eventHistoryWith({ eventType, details })),
      ).toThrow();
    }
  });
});

describe("server-supplied recording-event targets", () => {
  const assessmentDetails = {
    assessmentId: "assess:sha256:one",
    target: { kind: "revision", revisionId: "rev:sha256:one" },
    assessment: "accepted",
    replacesAssessmentIds: ["assess:sha256:old"],
    relatedObservationIds: ["obs:sha256:one", "obs:sha256:two"],
  };

  function withTargets(relationTargets: unknown) {
    const value = eventHistoryWith({
      eventType: "review_assessment_recorded",
      details: assessmentDetails,
    });
    return {
      ...value,
      entries: [{ ...value.entries[0], relationTargets }],
    };
  }

  it("carries relation targets for ids the entry's relationship fields name", () => {
    const targets = [
      { factId: "obs:sha256:one", eventId: "evt:sha256:recorded" },
      { factId: "assess:sha256:old", eventId: "evt:sha256:older" },
    ];
    expect(
      decodeEventHistory(withTargets(targets)).entries[0].relationTargets,
    ).toEqual(targets);
    const absent = decodeEventHistory(
      eventHistoryWith({
        eventType: "review_assessment_recorded",
        details: assessmentDetails,
      }),
    );
    expect(absent.entries[0].relationTargets).toBeUndefined();
  });

  it("rejects relation targets the entry cannot carry", () => {
    for (const invalid of [
      "evt:sha256:recorded",
      [{ factId: "obs:sha256:unnamed", eventId: "evt:sha256:recorded" }],
      [{ factId: "obs:sha256:one", eventId: "" }],
      [{ factId: "obs:sha256:one" }],
      [
        { factId: "obs:sha256:one", eventId: "evt:sha256:a" },
        { factId: "obs:sha256:one", eventId: "evt:sha256:b" },
      ],
    ]) {
      expect(() => decodeEventHistory(withTargets(invalid))).toThrow();
    }
    const unrelated = eventHistoryWith({
      eventType: "validation_check_recorded",
      details: {
        validationCheckId: "validation:sha256:one",
        target: { kind: "revision", revisionId: "rev:sha256:one" },
        checkName: "web",
        status: "passed",
        trigger: "manual",
      },
    });
    expect(() =>
      decodeEventHistory({
        ...unrelated,
        entries: [
          {
            ...unrelated.entries[0],
            relationTargets: [
              { factId: "validation:sha256:one", eventId: "evt:sha256:x" },
            ],
          },
        ],
      }),
    ).toThrow();
  });

  it("carries an optional recording event on each exact fact presentation", () => {
    const revision = {
      revisionId: "rev:sha256:target",
      objectArtifactContentHash: "sha256:target-artifact",
    };
    const fact = {
      factId: "obs:sha256:one",
      family: "observation",
      originRevision: revision,
      actorId: "actor:one",
      revisionCurrency: "current",
      familyState: "current",
      availability: "available",
    };
    const detail = (factPresentation: Record<string, unknown>) => ({
      schema: "pointbreak.review-change-revision",
      version: 1,
      changeId: "change:sha256:one",
      revision,
      membershipSupport: [],
      revisionCurrency: "current",
      relationClassification: "current",
      availability: "available",
      exactRevisionDocument: availableResource(revision),
      factPresentations: [factPresentation],
      factPorts: [],
      associations: [],
      diagnostics: [],
      projectionStamp: "sha256:generation",
    });
    expect(
      decodeChangeRevisionDetail(
        detail({ ...fact, recordingEventId: "evt:sha256:recorded" }),
      ).factPresentations[0].recordingEventId,
    ).toBe("evt:sha256:recorded");
    expect(
      decodeChangeRevisionDetail(detail(fact)).factPresentations[0]
        .recordingEventId,
    ).toBeUndefined();
    for (const recordingEventId of ["", 7, null]) {
      expect(() =>
        decodeChangeRevisionDetail(detail({ ...fact, recordingEventId })),
      ).toThrow("Revision detail DTO");
    }
  });
});
