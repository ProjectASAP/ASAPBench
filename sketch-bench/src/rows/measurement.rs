use super::*;

// ---------- the row's closures, in the framework's terms ----------

pub(super) type Built<P> = Vec<(P, Option<u64>)>;

pub(super) fn one_at_a_time<P>(
    passes: usize,
    mut build: impl FnMut(usize) -> Result<Vec<P>, BuildError>,
) -> Result<Built<P>, BuildError> {
    let mut out = Vec::with_capacity(passes);
    for _ in 0..passes {
        let before = heap_in_use();
        let mut one = build(1)?;
        let pass = one
            .pop()
            .ok_or_else(|| BuildError("asked for one pass, the row built none".into()))?;
        drop(one);
        let bytes = before
            .zip(heap_in_use())
            .map(|(before, after)| (after - before).max(0) as u64);
        out.push((pass, bytes));
    }
    Ok(out)
}

#[cfg(feature = "heap-track")]
fn heap_in_use() -> Option<i64> {
    Some(aqpbm_core::metrics::heap_track::snapshot().in_use)
}

#[cfg(not(feature = "heap-track"))]
fn heap_in_use() -> Option<i64> {
    None
}
//
// A wrapper hands back closures over a sketch and nothing else: how many units
// of work one pass covers, and what it answered, are read here.

/// A pass that only does work: its unit count is the work it covers, which the
/// row knows because it handed the stream over.
pub(super) fn timed(passes: Built<crate::wrappers::Pass>, work: u64) -> Measurement {
    passes
        .into_iter()
        .map(|(pass, heap_bytes_at_construction)| {
            Box::new(move || {
                let footprint = pass();
                Box::new(move || RunOutcome {
                    work,
                    memory_bytes: Some(footprint as u64),
                    heap_bytes_at_construction,
                    ..Default::default()
                }) as Report
            }) as CorePass
        })
        .collect()
}

/// A pass driven one unit at a time, so the clock can be read per call.
pub(super) fn stepped(passes: Built<StepPass>) -> Measurement {
    passes
        .into_iter()
        .map(|(pass, heap_bytes_at_construction)| {
            let StepPass {
                steps,
                step,
                footprint,
            } = pass;
            Box::new(move || {
                let latency_ns = Some(record_calls(steps, step));
                Box::new(move || RunOutcome {
                    work: steps as u64,
                    memory_bytes: Some(footprint() as u64),
                    latency_ns,
                    heap_bytes_at_construction,
                    ..Default::default()
                }) as Report
            }) as CorePass
        })
        .collect()
}

/// A pass that answers: the comparator scores what it said, here, once the
/// clock has stopped.
pub(super) fn answered<A: 'static>(
    passes: Built<QueryPass<A>>,
    score: Score<A>,
    metric: Metric,
) -> Measurement {
    passes
        .into_iter()
        .map(|(pass, heap_bytes_at_construction)| {
            let score = score.clone();
            Box::new(move || {
                let (answers, footprint) = pass();
                Box::new(move || RunOutcome {
                    work: answers.len() as u64,
                    memory_bytes: Some(footprint as u64),
                    heap_bytes_at_construction,
                    scores: if metric == Metric::Accuracy {
                        score(&answers)
                    } else {
                        Default::default()
                    },
                    ..Default::default()
                }) as Report
            }) as CorePass
        })
        .collect()
}
