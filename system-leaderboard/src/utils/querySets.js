export const querySetKey = (benchmark, workload) => `${benchmark}/${workload}`;

const participantKey = (r) => `${r.system}/${r.configuration}`;

function splitKey(key) {
  const [system, ...rest] = key.split("/");
  return { system, configuration: rest.join("/") };
}

function emptySet(benchmark, workload) {
  return {
    key: querySetKey(benchmark, workload),
    benchmark,
    workload,
    declaredQueries: null,
    truth: null,
    truthDescription: null,
    pendingReason: null,
    participants: new Map(),
  };
}

function participantOf(set, key) {
  if (!set.participants.has(key)) {
    set.participants.set(key, {
      key,
      ...splitKey(key),
      mode: null,
      reference: null,
      pending: [],
      record: null,
      index: -1,
    });
  }
  return set.participants.get(key);
}

export function querySetsOf(records, catalog) {
  const sets = new Map();
  const setOf = (benchmark, workload) => {
    const key = querySetKey(benchmark, workload);
    if (!sets.has(key)) sets.set(key, emptySet(benchmark, workload));
    return sets.get(key);
  };

  for (const [key, declared] of Object.entries(catalog?.query_sets ?? {})) {
    const benchmark = declared.benchmark ?? key.split("/")[0];
    const workload = declared.workload ?? key.split("/").slice(1).join("/");
    const set = setOf(benchmark, workload);
    set.declaredQueries = Array.isArray(declared.queries)
      ? declared.queries
      : null;
    set.truth = declared.truth ?? null;
    set.truthDescription = declared.truth_description ?? null;
    set.pendingReason = declared.pending_reason ?? null;
    for (const [name, p] of Object.entries(declared.participants ?? {})) {
      const participant = participantOf(set, name);
      participant.mode = p.mode ?? null;
      participant.reference = p.reference ?? null;
      participant.pending = p.pending ?? [];
    }
  }

  records.forEach((record, index) => {
    const set = setOf(record.benchmark, record.workload);
    const participant = participantOf(set, participantKey(record));
    participant.record = record;
    participant.index = index;
    participant.mode = participant.mode ?? record.mode;
    participant.reference = participant.reference ?? record.baseline ?? null;
    if (record.pending?.length) {
      participant.pending = [
        ...new Set([...participant.pending, ...record.pending]),
      ];
    }
    set.truthDescription = set.truthDescription ?? record.error_reference;
  });

  return [...sets.values()].map((set) => {
    const participants = [...set.participants.values()].sort(
      (a, b) =>
        (a.mode === "exact" ? 0 : 1) - (b.mode === "exact" ? 0 : 1) ||
        a.key.localeCompare(b.key),
    );
    const seen = [];
    for (const p of participants) {
      for (const q of p.record?.queries ?? []) {
        if (!seen.includes(q.query)) seen.push(q.query);
      }
    }
    const queries = set.declaredQueries ?? seen;
    const texts = {};
    for (const p of participants) {
      for (const q of p.record?.queries ?? []) {
        if (q.text && !texts[q.query]) texts[q.query] = q.text;
      }
    }
    return {
      ...set,
      queries,
      texts,
      participants,
      exact: participants.filter((p) => p.mode === "exact"),
      approximate: participants.filter((p) => p.mode !== "exact"),
      sources: [
        ...new Set(participants.map((p) => p.record?.source).filter(Boolean)),
      ],
    };
  });
}

export function findQuerySet(sets, benchmark, workload) {
  return sets.find((s) => s.benchmark === benchmark && s.workload === workload);
}

export const isPending = (participant, measurement) =>
  (participant?.pending ?? []).includes(measurement);
