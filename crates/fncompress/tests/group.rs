//! 按子文件夹分别推荐再压制 (ADR 0015) end to end: a folder is previewed in
//! 小组, each 小组's recommendation runs before any transcode and decides
//! its transcodes' quality, or ends them. Needs a scoring FFmpeg with
//! libvmaf.

mod common;

use std::path::{Path, PathBuf};

use fncompress::{
    app::{BatchRequest, ChooseRequest},
    db::TaskFilter,
    group::{CandidateStrategy, GroupRecommend},
    model::{AttemptKind, Task, TaskKind, TaskSource, TaskState},
};

/// The scoring FFmpeg: `FNCOMPRESS_SCORING_FFMPEG`, else the test FFmpeg
/// when it has libvmaf.
fn scorer(tools: &common::Tools) -> Option<PathBuf> {
    let path = std::env::var_os("FNCOMPRESS_SCORING_FFMPEG")
        .map_or_else(|| tools.ffmpeg.clone(), PathBuf::from);
    match fncompress_core::recommend::probe_scorer(&path) {
        Ok(_) => Some(path),
        Err(e) => {
            eprintln!("skipped: no usable scorer ({e}); set FNCOMPRESS_SCORING_FFMPEG");
            None
        }
    }
}

macro_rules! require_scorer {
    ($tools:expr) => {
        match scorer(&$tools) {
            Some(s) => s,
            None => return,
        }
    };
}

fn request(dir: &Path, opts: GroupRecommend) -> BatchRequest {
    BatchRequest {
        dir: dir.to_owned(),
        profile_id: Some("default".into()),
        recursive: true,
        force: false,
        include_attempted: false,
        files: None,
        scan_id: None,
        group_recommend: Some(opts),
    }
}

fn target(vmaf: f64) -> GroupRecommend {
    GroupRecommend {
        target_vmaf: vmaf,
        strategy: CandidateStrategy::Cheapest,
    }
}

fn of_group(tasks: &[Task], head: &Task) -> Vec<Task> {
    tasks
        .iter()
        .filter(|t| t.group_id == Some(head.id))
        .cloned()
        .collect()
}

async fn settle_all(h: &common::Harness, tasks: &[Task]) -> Vec<Task> {
    let mut out = Vec::new();
    for t in tasks {
        out.push(
            common::wait_for(&h.app, t.id, |t| {
                t.state.is_final() || t.state == TaskState::Pending
            })
            .await,
        );
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn each_subfolder_is_recommended_then_transcoded() {
    let tools = require_tools!();
    let scorer = require_scorer!(tools);
    let h = common::harness(&tools, common::plain(), |g| {
        g.scoring_ffmpeg = Some(scorer.clone())
    });
    let root = h.dir.path().join("media");
    common::sample(&tools, &root.join("A/e1.mkv"), 8);
    common::sample(&tools, &root.join("A/e2.mkv"), 6);
    common::sample(&tools, &root.join("B/x.mkv"), 6);
    let root = fncompress::scan::canonical(&root).unwrap();

    // Without a base profile named there is nothing to start from.
    let mut nameless = request(&root, target(90.0));
    nameless.profile_id = None;
    assert_eq!(
        h.app.preview_batch(&nameless).unwrap_err().code,
        "bad_request"
    );

    let preview = h.app.preview_batch(&request(&root, target(90.0))).unwrap();
    let groups = preview.groups.expect("小组 are previewed");
    let dirs: Vec<_> = groups.iter().map(|g| g.dir.clone()).collect();
    assert_eq!(dirs, [root.join("A"), root.join("B")]);
    assert_eq!(
        groups[0].files,
        [root.join("A/e1.mkv"), root.join("A/e2.mkv")]
    );
    assert_eq!((groups[0].width, groups[0].height), (320, 240));
    assert_eq!(groups[0].range, "SDR");
    assert_eq!(preview.files.len(), 3);

    let batch = h.app.submit_batch(&request(&root, target(90.0))).unwrap();
    assert!(batch.skipped.is_empty());
    let heads: Vec<_> = batch
        .tasks
        .iter()
        .filter(|t| t.kind == TaskKind::Recommend)
        .cloned()
        .collect();
    assert_eq!(heads.len(), 2);
    // B's one transcode is cancelled while it waits for B's recommendation.
    let lone = of_group(&batch.tasks, &heads[1]).remove(0);
    assert_eq!(h.app.cancel(lone.id).unwrap().state, TaskState::Cancelled);
    let head = &heads[0];
    assert_eq!(head.source, TaskSource::FolderBatch);
    assert_eq!(head.batch_id, Some(batch.batch_id));
    let info = head.group.as_ref().unwrap();
    assert_eq!(info.dir, root.join("A"));
    let waiting = of_group(&batch.tasks, head);
    assert_eq!(waiting.len(), 2);
    assert!(waiting
        .iter()
        .all(|t| t.state == TaskState::AwaitingRecommend && !t.snapshot.profile.predict_savings));

    let head = common::settled(&h.app, head.id).await;
    assert_eq!(head.state, TaskState::Chosen, "{head:?}");
    let pick = head.group.as_ref().unwrap().pick.clone().expect("a pick");
    let rec = head.recommendation.as_ref().unwrap();
    assert_eq!(rec.candidates.first(), Some(&pick), "cheapest");
    assert!(rec
        .trials
        .iter()
        .all(|t| t.preset.as_deref() == Some("ultrafast")));
    assert!(head.choice.is_none(), "no profile is saved");

    for t in settle_all(&h, &waiting).await {
        assert_eq!(t.state, TaskState::Published, "{t:?}");
        assert_eq!(t.snapshot.profile.quality, pick.quality);
        assert_eq!(t.profile_id, "default");
    }
    let other = common::settled(&h.app, heads[1].id).await;
    assert_eq!(other.state, TaskState::Chosen, "{other:?}");
    // Retried, it transcodes with B's pick, not the base quality.
    let b_pick = other.group.as_ref().unwrap().pick.clone().unwrap();
    let retried = h.app.retry(lone.id).unwrap();
    assert_eq!(retried.snapshot.profile.quality, b_pick.quality);
    assert_eq!(retried.snapshot.profile.preset, b_pick.preset);
    assert!(!retried.snapshot.profile.predict_savings);
    common::settled(&h.app, retried.id).await;

    // The pick can be kept as a profile afterwards; the transcodes stay.
    let saved = h
        .app
        .choose(
            head.id,
            &ChooseRequest {
                preset: pick.preset.clone(),
                quality: pick.quality,
                profile_id: None,
                name: None,
                transcode: false,
            },
        )
        .unwrap();
    assert_eq!(saved.task.state, TaskState::Chosen);
    assert_eq!(saved.profile.profile.quality, pick.quality);
    assert!(
        saved.profile.name.starts_with("推荐：A "),
        "{}",
        saved.profile.name
    );
    assert_eq!(saved.task.choice.unwrap().profile_id, saved.profile.id);
    assert!(h.app.db.profile(&saved.profile.id).unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_that_saves_too_little_is_not_transcoded_nor_recommended_again() {
    let tools = require_tools!();
    let scorer = require_scorer!(tools);
    let h = common::harness(&tools, common::plain(), |g| {
        g.scoring_ffmpeg = Some(scorer.clone());
        g.min_savings_pct = 99.9;
    });
    let root = h.dir.path().join("media");
    common::sample(&tools, &root.join("S01/e1.mkv"), 6);
    common::sample(&tools, &root.join("S01/e2.mkv"), 6);
    let root = fncompress::scan::canonical(&root).unwrap();

    let batch = h.app.submit_batch(&request(&root, target(90.0))).unwrap();
    let head = batch
        .tasks
        .iter()
        .find(|t| t.kind == TaskKind::Recommend)
        .unwrap();
    let head = common::settled(&h.app, head.id).await;
    assert_eq!(head.state, TaskState::InsufficientSavings, "{head:?}");
    let pick = head.group.as_ref().unwrap().pick.clone().expect("a pick");

    for t in settle_all(&h, &of_group(&batch.tasks, &head)).await {
        assert_eq!(t.state, TaskState::InsufficientSavings, "{t:?}");
        assert!(t.started_at.is_none(), "never transcoded");
        assert!(
            t.error
                .as_deref()
                .unwrap_or_default()
                .contains("预判收益不足"),
            "{t:?}"
        );
        // What would have been used, for a manual retry.
        assert_eq!(t.snapshot.profile.quality, pick.quality);
        let identity = fncompress_core::identity::FileIdentity::of(&t.path).unwrap();
        let attempt = h
            .app
            .db
            .attempt_for(&identity, &head.fingerprint)
            .unwrap()
            .expect("attempt recorded");
        assert_eq!(attempt.kind, AttemptKind::PredictedNoGain);
    }

    // The same settings skip the files; another strategy studies them again.
    let again = h.app.preview_batch(&request(&root, target(90.0))).unwrap();
    assert!(again.files.is_empty());
    assert!(again.skipped.iter().all(|s| s.code == "attempted"));
    let safest = GroupRecommend {
        strategy: CandidateStrategy::Safest,
        ..target(90.0)
    };
    assert_eq!(
        h.app
            .preview_batch(&request(&root, safest))
            .unwrap()
            .files
            .len(),
        2
    );

    // A manual retry of one transcodes it with the pick.
    let one = of_group(&batch.tasks, &head).remove(0);
    let retried = h.app.retry(one.id).unwrap();
    assert_eq!(retried.group_id, None);
    assert_eq!(retried.snapshot.profile.quality, pick.quality);
    assert!(!retried.snapshot.profile.predict_savings);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_group_is_retried_whole_and_cancelled_with_its_transcodes() {
    let tools = require_tools!();
    let scorer = require_scorer!(tools);
    let h = common::harness(&tools, common::plain(), |g| {
        g.scoring_ffmpeg = Some(scorer.clone())
    });
    let root = h.dir.path().join("media");
    common::sample(&tools, &root.join("a.mkv"), 6);
    common::sample(&tools, &root.join("b.mkv"), 6);
    common::sample(&tools, &root.join("c.mkv"), 6);
    let root = fncompress::scan::canonical(&root).unwrap();

    // VMAF 100 is out of reach: the recommendation fails.
    let batch = h.app.submit_batch(&request(&root, target(100.0))).unwrap();
    let head = batch
        .tasks
        .iter()
        .find(|t| t.kind == TaskKind::Recommend)
        .unwrap()
        .clone();
    let transcodes = of_group(&batch.tasks, &head);
    assert_eq!(transcodes.len(), 3);
    // Cancelling one transcode leaves the 小组 alone.
    let cancelled = h.app.cancel(transcodes[2].id).unwrap();
    assert_eq!(cancelled.state, TaskState::Cancelled);

    let failed = common::settled(&h.app, head.id).await;
    assert_eq!(failed.state, TaskState::Failed, "{failed:?}");
    let error = failed.error.clone().unwrap();
    assert!(error.starts_with("推荐失败："), "{error}");
    let ended = settle_all(&h, &transcodes[..2]).await;
    assert!(ended
        .iter()
        .all(|t| t.state == TaskState::Failed && t.error.as_deref() == Some(error.as_str())));
    // Nothing is recorded: a retry may succeed.
    for t in &ended {
        let identity = fncompress_core::identity::FileIdentity::of(&t.path).unwrap();
        assert!(h
            .app
            .db
            .attempts_for_identity(&identity)
            .unwrap()
            .is_empty());
    }
    // A transcode of an undecided 小组 is retried on the 小组.
    assert_eq!(
        h.app.retry(ended[0].id).unwrap_err().code,
        "group_undecided"
    );

    let retried = h.app.retry(head.id).unwrap();
    assert_eq!(retried.id, head.id);
    let states = |h: &common::Harness| -> Vec<TaskState> {
        let mut list = h
            .app
            .db
            .tasks(&TaskFilter {
                group_id: Some(head.id),
                ..Default::default()
            })
            .unwrap();
        list.sort_by_key(|t| t.id);
        list.iter().map(|t| t.state).collect()
    };
    assert_eq!(
        states(&h),
        [
            TaskState::AwaitingRecommend,
            TaskState::AwaitingRecommend,
            TaskState::Cancelled
        ]
    );

    // Cancelling the recommendation ends the transcodes waiting for it.
    h.app.cancel(head.id).unwrap();
    let head = common::settled(&h.app, head.id).await;
    assert_eq!(head.state, TaskState::Cancelled);
    assert_eq!(
        states(&h),
        [
            TaskState::Cancelled,
            TaskState::Cancelled,
            TaskState::Cancelled
        ]
    );
}
