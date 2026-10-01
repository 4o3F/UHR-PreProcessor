//! Byte-weighted bounded extraction queues, with collection in plan order.

use crate::split_plan::ExtractionTask;
use std::{
    collections::VecDeque,
    io::{BufRead, Read},
    sync::mpsc::{self, Receiver},
    thread,
    time::Instant,
};

const CHUNK_PATCHES: usize = 32;

pub(crate) struct ScheduleLimits {
    pub workers: usize,
    pub queue_capacity: usize,
    pub capacity_bytes: usize,
    pub line_limit: usize,
}

struct PlanChunks<B: BufRead> {
    reader: B,
    line_limit: usize,
    pending: Option<ExtractionTask>,
    previous_key: Option<(String, u32, u32)>,
}

struct ChunkTask {
    sequence: u64,
    tasks: Vec<ExtractionTask>,
}

struct ChunkResult<R> {
    sequence: u64,
    result: Result<R, String>,
}

impl<B: BufRead> PlanChunks<B> {
    fn read_task(&mut self) -> Result<Option<ExtractionTask>, String> {
        let mut line = Vec::new();
        let count = (&mut self.reader)
            .take(self.line_limit as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("read plan: {e}"))?;
        if count == 0 {
            return Ok(None);
        }
        if count > self.line_limit {
            return Err("plan record exceeds budgeted metadata size".into());
        }
        let task: ExtractionTask =
            serde_json::from_slice(&line).map_err(|e| format!("parse plan task: {e}"))?;
        let key = (task.scene_id.clone(), task.pixel_y, task.pixel_x);
        if self
            .previous_key
            .as_ref()
            .is_some_and(|previous| previous >= &key)
        {
            return Err("plan tasks are not strictly sorted".into());
        }
        self.previous_key = Some(key);
        Ok(Some(task))
    }

    fn next(
        &mut self,
        capacity: usize,
        workers: usize,
        weight: &impl Fn(&ExtractionTask) -> Result<usize, String>,
    ) -> Result<Option<(Vec<ExtractionTask>, usize)>, String> {
        let first = match self.pending.take() {
            Some(task) => Some(task),
            None => self.read_task()?,
        };
        let Some(first) = first else { return Ok(None) };
        let mut bytes = weight(&first)?;
        if bytes == 0 || bytes > capacity {
            return Err("one task exceeds available memory budget".into());
        }
        // Give multiple workers a share of admission credits. A single heavy
        // patch may exceed that share, but still must fit the global capacity.
        let chunk_capacity = bytes.max(capacity / workers);
        let mut chunk = vec![first];
        while chunk.len() < CHUNK_PATCHES {
            let Some(task) = self.read_task()? else { break };
            let next_bytes = weight(&task)?;
            if next_bytes == 0 || next_bytes > capacity {
                return Err("one task exceeds available memory budget".into());
            }
            let previous = chunk.last().expect("nonempty chunk");
            if task.scene_id != previous.scene_id
                || task.pixel_y != previous.pixel_y
                || previous.pixel_x.checked_add(previous.width) != Some(task.pixel_x)
                || next_bytes > chunk_capacity - bytes
            {
                self.pending = Some(task);
                break;
            }
            bytes += next_bytes;
            chunk.push(task);
        }
        Ok(Some((chunk, bytes)))
    }
}

/// Credits cover queued, executing AND completed-but-uncollected chunks.
/// The main collector owns admission accounting; every error drops both channel
/// directions before joining. Worker state is constructed locally, without Send.
pub(crate) fn execute<W, R: Send>(
    plan: impl BufRead,
    limits: ScheduleLimits,
    weight: impl Fn(&ExtractionTask) -> Result<usize, String>,
    initialize: impl Fn(usize) -> Result<W, String> + Sync,
    process: impl Fn(&mut W, Vec<ExtractionTask>) -> Result<R, String> + Sync,
    result_rows: impl Fn(&R) -> usize,
    mut collect: impl FnMut(R) -> Result<(), String>,
) -> Result<(), String> {
    let ScheduleLimits {
        workers,
        queue_capacity,
        capacity_bytes,
        line_limit,
    } = limits;
    if workers == 0 || queue_capacity == 0 || capacity_bytes == 0 || line_limit == 0 {
        return Err("scheduler limits must be positive".into());
    }
    let slots = queue_capacity
        .checked_add(1)
        .ok_or("scheduler queue size overflow")?;
    let max_pending = workers
        .checked_mul(slots)
        .ok_or("scheduler queue size overflow")?;
    let mut chunks = PlanChunks {
        reader: plan,
        line_limit,
        pending: None,
        previous_key: None,
    };
    let parent = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    thread::scope(|scope| {
        let mut senders = Vec::new();
        let mut receivers: Vec<Receiver<ChunkResult<R>>> = Vec::new();
        let mut handles = Vec::new();
        let result = (|| {
            for worker_id in 0..workers {
                let (tasks_tx, tasks_rx) = mpsc::sync_channel::<ChunkTask>(queue_capacity);
                let (results_tx, results_rx) = mpsc::sync_channel(queue_capacity);
                let initialize = &initialize;
                let process = &process;
                let parent = parent.clone();
                let dispatch = dispatch.clone();
                let handle = thread::Builder::new()
                    .name(format!("uhr-extractor-{worker_id}"))
                    .spawn_scoped(scope, move || {
                        tracing::dispatcher::with_default(&dispatch, || {
                            crate::logging::context(
                                tracing::error_span!(parent: &parent, "worker", worker_id),
                                "EXTRACTION_WORKER_FAILED",
                                || {
                                    let mut state = None;
                                    for ChunkTask { sequence, tasks } in tasks_rx {
                                        let result = crate::logging::context(
                                            tracing::error_span!(
                                                "chunk",
                                                chunk_id = sequence,
                                                planned_rows = tasks.len()
                                            ),
                                            "EXTRACTION_CHUNK_FAILED",
                                            || {
                                                if state.is_none() {
                                                    state = Some(initialize(worker_id)?);
                                                }
                                                process(
                                                    state.as_mut().expect("initialized worker"),
                                                    tasks,
                                                )
                                            },
                                        );
                                        match result {
                                            Ok(result) => {
                                                let started = Instant::now();
                                                let sent = results_tx.send(ChunkResult {
                                                    sequence,
                                                    result: Ok(result),
                                                });
                                                crate::logging::pipeline_wait(
                                                    "write",
                                                    started.elapsed().as_secs_f64(),
                                                );
                                                if sent.is_err() {
                                                    break;
                                                }
                                            }
                                            Err(error) => {
                                                let _ = results_tx.send(ChunkResult {
                                                    sequence,
                                                    result: Err(error.clone()),
                                                });
                                                return Err(error);
                                            }
                                        }
                                    }
                                    Ok(())
                                },
                            )
                        })
                    })
                    .map_err(|e| format!("start extraction worker {worker_id}: {e}"))?;
                senders.push(tasks_tx);
                receivers.push(results_rx);
                handles.push(handle);
            }
            let mut pending = VecDeque::new();
            let mut per_worker = vec![0; workers];
            let mut reserved = 0usize;
            let mut next_worker = 0;
            let mut sequence = 0u64;
            let mut next_chunk = None;
            let mut exhausted = false;
            loop {
                while pending.len() < max_pending && per_worker[next_worker] < slots {
                    if next_chunk.is_none() && !exhausted {
                        next_chunk = chunks.next(capacity_bytes, workers, &weight)?;
                        exhausted = next_chunk.is_none();
                    }
                    let Some((_, bytes)) = &next_chunk else { break };
                    if *bytes > capacity_bytes - reserved {
                        break;
                    }
                    let (chunk, bytes) = next_chunk.take().expect("prefetched chunk");
                    let expected_rows = chunk.len();
                    let started = Instant::now();
                    senders[next_worker]
                        .send(ChunkTask {
                            sequence,
                            tasks: chunk,
                        })
                        .map_err(|_| "extraction worker stopped".to_string())?;
                    crate::logging::pipeline_wait("task", started.elapsed().as_secs_f64());
                    pending.push_back((next_worker, bytes, sequence, expected_rows));
                    sequence = sequence.checked_add(1).ok_or("chunk sequence overflow")?;
                    per_worker[next_worker] += 1;
                    reserved += bytes;
                    next_worker = (next_worker + 1) % workers;
                    crate::logging::pipeline_sample(reserved, pending.len());
                }
                let Some((worker, bytes, sequence, expected_rows)) = pending.pop_front() else {
                    break;
                };
                crate::logging::context(
                    tracing::error_span!("collector", worker_id = worker, chunk_id = sequence),
                    "EXTRACTION_COLLECT_FAILED",
                    || {
                        let started = Instant::now();
                        let completed = receivers[worker]
                            .recv()
                            .map_err(|_| "extraction worker disconnected".to_string())?;
                        crate::logging::pipeline_wait("collect", started.elapsed().as_secs_f64());
                        if completed.sequence != sequence {
                            return Err(format!(
                                "worker result sequence mismatch: expected {sequence}, received {}",
                                completed.sequence
                            ));
                        }
                        let result = completed.result?;
                        let received_rows = result_rows(&result);
                        if received_rows != expected_rows {
                            return Err(format!(
                                "worker result count mismatch for chunk {sequence}: expected {expected_rows}, received {received_rows}"
                            ));
                        }
                        // A slow writer still holds its complete task credits.
                        collect(result)
                    },
                )?;
                reserved -= bytes;
                per_worker[worker] -= 1;
                crate::logging::pipeline_sample(reserved, pending.len());
            }
            Ok(())
        })();
        drop(senders);
        drop(receivers);
        let mut joined = Ok(());
        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    if joined.is_ok() {
                        joined = Err(error);
                    }
                }
                Err(_) => {
                    tracing::error!(
                        error_code = "EXTRACTION_WORKER_PANICKED",
                        "extraction worker panicked"
                    );
                    joined = Err("extraction worker panicked".into());
                }
            }
        }
        crate::logging::pipeline_sample(0, 0);
        result.and(joined)
    })
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        io::Cursor,
        rc::Rc,
        sync::{
            Arc, Barrier, Condvar, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::*;

    fn limits(workers: usize) -> ScheduleLimits {
        ScheduleLimits {
            workers,
            queue_capacity: 1,
            capacity_bytes: 4096,
            line_limit: 1024 * 1024,
        }
    }

    fn plan(coordinates: &[(&str, u32, u32)]) -> String {
        coordinates
            .iter()
            .map(|(scene, x, y)| {
                serde_json::json!({
                    "patch_id": format!("{x:x}{y:x}"), "scene_id": scene,
                    "scene_group_id": scene, "spatial_unit_id": "unit", "split": "train",
                    "pixel_x": x, "pixel_y": y, "width": 8, "height": 8,
                    "world_bbox": {"min_x": 0.0, "min_y": 0.0, "max_x": 8.0, "max_y": 8.0},
                    "class_histogram": [64], "valid_pixel_count": 64, "valid_ratio": 1.0,
                    "output_image_path": "unused", "output_label_path": "unused"
                })
                .to_string()
                    + "\n"
            })
            .collect()
    }

    #[test]
    fn chunks_bound_contiguous_runs_and_split_at_gaps_rows_and_scenes() {
        let mut coordinates: Vec<_> = (0..40).map(|x| ("a", x * 8, 0)).collect();
        coordinates.extend([("a", 400, 0), ("a", 0, 8), ("b", 0, 0)]);
        let mut chunks = PlanChunks {
            reader: Cursor::new(plan(&coordinates)),
            line_limit: 1024 * 1024,
            pending: None,
            previous_key: None,
        };
        let mut lengths = Vec::new();
        while let Some((chunk, _)) = chunks.next(usize::MAX, 1, &|_| Ok(1)).unwrap() {
            lengths.push(chunk.len());
        }
        assert_eq!(lengths, [32, 8, 1, 1, 1]);
    }

    #[test]
    fn byte_capacity_splits_a_contiguous_run_without_losing_tasks() {
        let coordinates: Vec<_> = (0..7).map(|x| ("a", x * 8, 0)).collect();
        let mut chunks = PlanChunks {
            reader: Cursor::new(plan(&coordinates)),
            line_limit: 4096,
            pending: None,
            previous_key: None,
        };
        let mut lengths = Vec::new();
        let mut positions = Vec::new();
        while let Some((chunk, bytes)) = chunks.next(7, 1, &|_| Ok(2)).unwrap() {
            assert!(bytes <= 7);
            lengths.push(chunk.len());
            positions.extend(chunk.iter().map(|task| task.pixel_x));
        }
        assert_eq!(lengths, [3, 3, 1]);
        assert_eq!(positions, [0, 8, 16, 24, 32, 40, 48]);
    }

    #[test]
    fn large_contiguous_chunks_share_admission_credits_across_workers() {
        let coordinates: Vec<_> = (0..12).map(|x| ("a", x * 8, 0)).collect();
        let mut results = Vec::new();
        execute(
            Cursor::new(plan(&coordinates)),
            ScheduleLimits {
                workers: 4,
                queue_capacity: 2,
                capacity_bytes: 120,
                line_limit: 4096,
            },
            |_| Ok(10),
            Ok,
            |id, tasks| {
                assert_eq!(
                    tasks.len(),
                    3,
                    "one chunk must not monopolize the global budget"
                );
                Ok((*id, tasks.len()))
            },
            |result| result.1,
            |result| {
                results.push(result);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(results, [(0, 3), (1, 3), (2, 3), (3, 3)]);
    }

    #[test]
    fn slow_collection_keeps_live_result_bytes_within_weighted_capacity() {
        struct ResultLease(Vec<(String, u32)>, usize, Arc<AtomicUsize>);
        impl Drop for ResultLease {
            fn drop(&mut self) {
                self.2.fetch_sub(self.1, Ordering::SeqCst);
            }
        }
        let live = Arc::new(AtomicUsize::new(0));
        let peak = AtomicUsize::new(0);
        let coordinates: Vec<_> = (0..6)
            .map(|y| ("a", 0, y * 8))
            .chain((0..4).map(|y| ("b", 0, y * 8)))
            .collect();
        let weight = |task: &ExtractionTask| if task.scene_id == "a" { 20 } else { 30 };
        let mut collected = Vec::new();
        execute(
            Cursor::new(plan(&coordinates)),
            ScheduleLimits {
                workers: 4,
                queue_capacity: 8,
                capacity_bytes: 50,
                line_limit: 4096,
            },
            |task| Ok(weight(task)),
            |_| Ok(()),
            |_, tasks| {
                let bytes = tasks.iter().map(weight).sum();
                let occupied = live.fetch_add(bytes, Ordering::SeqCst) + bytes;
                peak.fetch_max(occupied, Ordering::SeqCst);
                assert!(
                    occupied <= 50,
                    "completed results lost their admission credits"
                );
                Ok(ResultLease(
                    tasks
                        .iter()
                        .map(|task| (task.scene_id.clone(), task.pixel_y))
                        .collect(),
                    bytes,
                    live.clone(),
                ))
            },
            |result| result.0.len(),
            |result| {
                std::thread::sleep(std::time::Duration::from_millis(2));
                assert!(live.load(Ordering::SeqCst) <= 50);
                collected.extend(result.0.iter().cloned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert!(peak.load(Ordering::SeqCst) > 0);
        assert_eq!(
            collected,
            coordinates
                .iter()
                .map(|(scene, _, y)| (scene.to_string(), *y))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn oversized_tasks_records_and_invalid_limits_fail_before_worker_initialization() {
        let initialized = AtomicUsize::new(0);
        for (capacity_bytes, line_limit, queue_capacity) in
            [(1, 4096, 1), (8, 64, 1), (8, 4096, usize::MAX)]
        {
            let result = execute(
                Cursor::new(plan(&[("a", 0, 0)])),
                ScheduleLimits {
                    workers: 2,
                    queue_capacity,
                    capacity_bytes,
                    line_limit,
                },
                |_| Ok(2),
                |_| {
                    initialized.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                |_, _| Ok(()),
                |_| 1,
                |_| Ok(()),
            );
            assert!(result.is_err());
        }
        assert_eq!(initialized.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ordered_collection_survives_out_of_order_completion_and_reuses_local_state() {
        let barrier = Barrier::new(2);
        let finish_order = Mutex::new(Vec::new());
        let finished = Condvar::new();
        let mut collected = Vec::new();
        execute(
            Cursor::new(plan(&[
                ("a", 0, 0),
                ("a", 0, 8),
                ("a", 0, 16),
                ("a", 0, 24),
            ])),
            limits(2),
            |_| Ok(1),
            |id| Ok((id, thread::current().id(), Rc::new(Cell::new(0)))),
            |(id, thread_id, calls), tasks| {
                assert_eq!(*thread_id, thread::current().id());
                calls.set(calls.get() + 1);
                barrier.wait();
                let mut order = finish_order.lock().unwrap();
                if *id == 0 {
                    order = finished
                        .wait_while(order, |order| order.len().is_multiple_of(2))
                        .unwrap();
                }
                order.push(*id);
                finished.notify_all();
                Ok((tasks[0].pixel_y, calls.get()))
            },
            |_| 1,
            |result| {
                collected.push(result);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*finish_order.lock().unwrap(), [1, 0, 1, 0]);
        assert_eq!(collected, [(0, 1), (8, 1), (16, 2), (24, 2)]);
    }

    #[test]
    fn all_error_paths_join_workers_and_drop_local_state() {
        struct State(Arc<AtomicUsize>, usize);
        impl Drop for State {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        for failure in [
            "initialize",
            "process",
            "late_process",
            "collect",
            "panic",
            "parse",
            "order",
        ] {
            let alive = Arc::new(AtomicUsize::new(0));
            let mut source = plan(&[("a", 0, 0), ("a", 0, 8), ("a", 0, 16)]);
            if failure == "parse" {
                source.push_str("invalid\n");
            }
            if failure == "order" {
                source.push_str(&plan(&[("a", 0, 0)]));
            }
            let result = execute(
                Cursor::new(source),
                limits(2),
                |_| Ok(1),
                |_| {
                    if failure == "initialize" {
                        return Err("injected initialization error".into());
                    }
                    alive.fetch_add(1, Ordering::SeqCst);
                    Ok(State(alive.clone(), 0))
                },
                |state, tasks| {
                    state.1 += 1;
                    assert_ne!(failure, "panic", "injected worker panic");
                    if failure == "process" || (failure == "late_process" && state.1 == 2) {
                        return Err("injected processing error".into());
                    }
                    Ok(tasks.len())
                },
                |rows| *rows,
                |_| {
                    if failure == "collect" {
                        Err("injected collector error".into())
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(result.is_err(), "missing failure: {failure}");
            assert_eq!(
                alive.load(Ordering::SeqCst),
                0,
                "unjoined worker: {failure}"
            );
        }
    }

    #[test]
    fn missing_or_extra_results_fail_before_collection_and_join_workers() {
        struct State(Arc<AtomicUsize>);
        impl Drop for State {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        for returned in [0, 2] {
            let alive = Arc::new(AtomicUsize::new(0));
            let mut collected = false;
            let error = execute(
                Cursor::new(plan(&[("a", 0, 0), ("a", 0, 8)])),
                limits(2),
                |_| Ok(1),
                |_| {
                    alive.fetch_add(1, Ordering::SeqCst);
                    Ok(State(alive.clone()))
                },
                |_, _| Ok(vec![0; returned]),
                Vec::len,
                |_| {
                    collected = true;
                    Ok(())
                },
            )
            .unwrap_err();
            assert!(error.contains("result count mismatch"), "{error}");
            assert!(!collected);
            assert_eq!(alive.load(Ordering::SeqCst), 0);
        }
    }

    /// Generates one JSON line at a time; the test itself never stores the plan.
    struct GeneratedPlan {
        total: usize,
        next: usize,
        line: Vec<u8>,
        offset: usize,
        loaded: Arc<AtomicUsize>,
    }

    impl BufRead for GeneratedPlan {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if self.offset == self.line.len() && self.next < self.total {
                self.line = plan(&[(
                    "a",
                    (self.next % 128) as u32 * 8,
                    (self.next / 128) as u32 * 8,
                )])
                .into_bytes();
                self.offset = 0;
                self.next += 1;
                self.loaded.store(self.next, Ordering::SeqCst);
            }
            Ok(&self.line[self.offset..])
        }

        fn consume(&mut self, amount: usize) {
            self.offset += amount;
        }
    }

    impl Read for GeneratedPlan {
        fn read(&mut self, target: &mut [u8]) -> std::io::Result<usize> {
            let source = self.fill_buf()?;
            let count = source.len().min(target.len());
            target[..count].copy_from_slice(&source[..count]);
            self.consume(count);
            Ok(count)
        }
    }

    #[test]
    fn growing_streamed_plans_keep_prefetch_and_results_bounded_and_ordered() {
        use sha2::{Digest, Sha256};
        struct ResultLease(Vec<(u32, u32)>, Arc<AtomicUsize>);
        impl Drop for ResultLease {
            fn drop(&mut self) {
                self.1.fetch_sub(self.0.len(), Ordering::SeqCst);
            }
        }
        for total in [1024, 16_384, 65_536] {
            let mut reference = None;
            for (workers, queue_capacity) in [(1, 1), (2, 8), (4, 2)] {
                let loaded = Arc::new(AtomicUsize::new(0));
                let live = Arc::new(AtomicUsize::new(0));
                let peak = AtomicUsize::new(0);
                let mut collected = 0;
                let mut digest = Sha256::new();
                let capacity = 128;
                execute(
                    GeneratedPlan {
                        total,
                        next: 0,
                        line: Vec::new(),
                        offset: 0,
                        loaded: loaded.clone(),
                    },
                    ScheduleLimits {
                        workers,
                        queue_capacity,
                        capacity_bytes: capacity,
                        line_limit: 4096,
                    },
                    |_| Ok(1),
                    |_| Ok(()),
                    |_, tasks| {
                        let occupied = live.fetch_add(tasks.len(), Ordering::SeqCst) + tasks.len();
                        peak.fetch_max(occupied, Ordering::SeqCst);
                        assert!(occupied <= capacity);
                        Ok(ResultLease(
                            tasks.iter().map(|t| (t.pixel_x, t.pixel_y)).collect(),
                            live.clone(),
                        ))
                    },
                    |result| result.0.len(),
                    |result| {
                        // Admission credits + one prefetched chunk + one lookahead.
                        assert!(
                            loaded.load(Ordering::SeqCst) - collected
                                <= capacity + CHUNK_PATCHES + 1
                        );
                        for &(x, y) in &result.0 {
                            assert_eq!(
                                (x, y),
                                ((collected % 128) as u32 * 8, (collected / 128) as u32 * 8)
                            );
                            digest.update(x.to_le_bytes());
                            digest.update(y.to_le_bytes());
                            collected += 1;
                        }
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(collected, total);
                assert_eq!(loaded.load(Ordering::SeqCst), total);
                assert_eq!(live.load(Ordering::SeqCst), 0);
                assert!(peak.load(Ordering::SeqCst) > 0);
                let digest = digest.finalize();
                if let Some(reference) = reference {
                    assert_eq!(digest, reference);
                } else {
                    reference = Some(digest);
                }
            }
        }
    }
}
