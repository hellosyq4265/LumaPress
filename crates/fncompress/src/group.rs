//! 按子文件夹分别推荐再压制 (ADR 0015): a folder is split into groups, one
//! per directory that holds videos directly, and each group again by
//! resolution and 动态范围路线 (小组). Each 小组 gets one 样片推荐 of its
//! highest-bitrate file with the base profile's own preset; the candidate
//! the strategy picks fills the quality of the 小组's transcodes, or ends
//! them when it saves too little on the samples.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use fncompress_core::{
    recommend::{AutoMethod, RecommendCandidate, RecommendRequest, SampleSpec},
    route::RangeRoute,
    settings::Profile,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What a folder recommendation asks for besides the base profile.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupRecommend {
    /// Every sample's mean VMAF must reach this (default 95).
    #[serde(default = "default_target")]
    pub target_vmaf: f64,
    #[serde(default)]
    pub strategy: CandidateStrategy,
}

fn default_target() -> f64 {
    fncompress_core::recommend::DEFAULT_TARGET_VMAF
}

impl Default for GroupRecommend {
    fn default() -> Self {
        Self {
            target_vmaf: default_target(),
            strategy: CandidateStrategy::default(),
        }
    }
}

impl GroupRecommend {
    pub fn validate(&self) -> Result<(), String> {
        self.request(&Profile::default()).validate()
    }

    /// 设置指纹 of the 小组's files: the base profile without its quality,
    /// the target and the strategy. While these stay, a file found
    /// 预判收益不足 is not recommended again.
    pub fn fingerprint(&self, base: &Profile) -> String {
        let without_quality = Profile {
            quality: 0,
            ..base.clone()
        };
        let strategy = match self.strategy {
            CandidateStrategy::Cheapest => "cheapest",
            CandidateStrategy::Balanced => "balanced",
            CandidateStrategy::Safest => "safest",
        };
        format!(
            "group-{}-vmaf{}-{strategy}",
            without_quality.fingerprint(),
            self.target_vmaf
        )
    }

    /// The recommendation of one 小组: 4 × 10 s samples picked by bitrate,
    /// only the base profile's own preset.
    pub fn request(&self, base: &Profile) -> RecommendRequest {
        // An encoder without presets (VAAPI) takes the empty list.
        let presets = if base.encoder.presets().is_empty() {
            Vec::new()
        } else {
            base.preset_or_default().into_iter().collect()
        };
        RecommendRequest {
            target_vmaf: self.target_vmaf,
            samples: SampleSpec::Auto {
                method: AutoMethod::Bitrate,
                count: fncompress_core::recommend::DEFAULT_SAMPLE_COUNT,
                secs: fncompress_core::recommend::DEFAULT_SAMPLE_SECS,
            },
            presets: Some(presets),
        }
    }
}

/// The recommendation of a 小组: which files it stands for and what it
/// decided.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct GroupInfo {
    #[schema(value_type = String)]
    pub dir: PathBuf,
    pub width: u32,
    pub height: u32,
    pub range: String,
    pub options: GroupRecommend,
    /// The candidate the strategy picked, once the recommendation ended
    /// with one: used for the transcodes, or found to save too little.
    pub pick: Option<RecommendCandidate>,
}

/// Facts about one file that will be transcoded, for grouping.
#[derive(Debug, Clone, PartialEq)]
pub struct FileFacts {
    pub path: PathBuf,
    /// Source picture size.
    pub width: u32,
    pub height: u32,
    /// [`range_label`] of its route.
    pub range: String,
    /// Average bitrate of the whole file.
    pub bitrate: Option<u64>,
}

/// One 小组 of a folder, as the preview shows it and submission queues it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct GroupPreview {
    /// The directory that holds the files directly.
    #[schema(value_type = String)]
    pub dir: PathBuf,
    pub width: u32,
    pub height: u32,
    /// 动态范围路线, e.g. `SDR`, `HDR10`, `杜比视界 P8.1`.
    pub range: String,
    /// The file the recommendation samples: the highest average bitrate.
    #[schema(value_type = String)]
    pub representative: PathBuf,
    pub bitrate: Option<u64>,
    /// Every file of the 小组, the representative included, sorted.
    #[schema(value_type = Vec<String>)]
    pub files: Vec<PathBuf>,
}

/// Splits files by directory, resolution and 动态范围路线. Groups come
/// sorted by directory, then resolution (largest first), then range.
pub fn group_files(files: Vec<FileFacts>) -> Vec<GroupPreview> {
    let mut groups: BTreeMap<(PathBuf, std::cmp::Reverse<u64>, String, u32), Vec<FileFacts>> =
        BTreeMap::new();
    for f in files {
        let dir = f.path.parent().map(Path::to_owned).unwrap_or_default();
        let area = std::cmp::Reverse(u64::from(f.width) * u64::from(f.height));
        groups
            .entry((dir, area, f.range.clone(), f.width))
            .or_default()
            .push(f);
    }
    groups
        .into_iter()
        .map(|((dir, _, range, _), mut files)| {
            files.sort_by(|a, b| a.path.cmp(&b.path));
            // The first of the highest bitrates; an unknown one counts lowest.
            let rep = files
                .iter()
                .reduce(|best, f| if f.bitrate > best.bitrate { f } else { best })
                .expect("a group has files");
            GroupPreview {
                dir,
                width: rep.width,
                height: rep.height,
                range,
                representative: rep.path.clone(),
                bitrate: rep.bitrate,
                files: files.iter().map(|f| f.path.clone()).collect(),
            }
        })
        .collect()
}

/// How a 小组 names its 动态范围路线: the route decides the encode steps
/// and the checks, so files of different routes are never one 小组.
pub fn range_label(range: &RangeRoute) -> String {
    fn profile(c: &fncompress_core::probe::DoviConfig) -> String {
        match c.profile {
            8 => format!("P8.{}", c.bl_compat_id),
            p => format!("P{p}"),
        }
    }
    match range {
        RangeRoute::Sdr => "SDR".into(),
        RangeRoute::Hdr10 => "HDR10".into(),
        RangeRoute::Hdr10Plus => "HDR10+".into(),
        RangeRoute::Hlg => "HLG".into(),
        RangeRoute::DolbyVision {
            source,
            output,
            hdr10_plus,
        } => {
            let mut label = format!("杜比视界 {}", profile(source));
            if output != source {
                label.push_str(&format!(" → {}", profile(output)));
            }
            if *hdr10_plus {
                label.push_str(" + HDR10+");
            }
            label
        }
    }
}

/// 候选策略: which candidate of a 小组's recommendation is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStrategy {
    /// 最省空间: the smallest output.
    #[default]
    Cheapest,
    /// 折中: the middle candidate; of two, the safer one.
    Balanced,
    /// 最稳妥: the highest 最低样片分.
    Safest,
}

/// What a 小组's recommendation decides for its transcodes.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Transcode with this candidate's preset and quality.
    Transcode(RecommendCandidate),
    /// The candidate saves less than the threshold on the samples:
    /// 预判收益不足 for every file.
    NoGain {
        candidate: RecommendCandidate,
        saved_pct: f64,
    },
    /// No quality reached the target.
    NoCandidate,
}

/// Picks from `candidates` (one preset's, cheapest first, as the
/// recommendation lists them) and checks the saving on the samples against
/// `min_savings_pct`.
pub fn judge(
    candidates: &[RecommendCandidate],
    strategy: CandidateStrategy,
    min_savings_pct: f64,
) -> Verdict {
    let picked = match strategy {
        CandidateStrategy::Cheapest => candidates.first(),
        CandidateStrategy::Balanced => candidates.get(candidates.len() / 2),
        CandidateStrategy::Safest => candidates.last(),
    };
    let Some(c) = picked else {
        return Verdict::NoCandidate;
    };
    let saved = saved_pct(c);
    if saved < min_savings_pct {
        return Verdict::NoGain {
            candidate: c.clone(),
            saved_pct: saved,
        };
    }
    Verdict::Transcode(c.clone())
}

/// What a 小组's transcode takes from its pick: the quality, and the preset
/// unless the encoder has none (the profile keeps its unused value).
pub fn apply(pick: &RecommendCandidate, profile: &mut Profile) {
    profile.quality = pick.quality;
    if pick.preset.is_some() {
        profile.preset = pick.preset.clone();
    }
}

/// Share of the samples' video a candidate saves, in percent.
pub fn saved_pct(c: &RecommendCandidate) -> f64 {
    (1.0 - c.size_ratio) * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(path: &str, size: (u32, u32), range: &str, bitrate: Option<u64>) -> FileFacts {
        FileFacts {
            path: path.into(),
            width: size.0,
            height: size.1,
            range: range.into(),
            bitrate,
        }
    }

    fn paths(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    fn dovi(profile: u8, compat: u8) -> fncompress_core::probe::DoviConfig {
        fncompress_core::probe::DoviConfig {
            version_major: 1,
            version_minor: 0,
            profile,
            level: 6,
            rpu_present: true,
            el_present: profile == 7,
            bl_present: true,
            bl_compat_id: compat,
            md_compression: 0,
        }
    }

    #[test]
    fn ranges_are_named_by_route() {
        assert_eq!(range_label(&RangeRoute::Sdr), "SDR");
        assert_eq!(range_label(&RangeRoute::Hdr10), "HDR10");
        assert_eq!(range_label(&RangeRoute::Hdr10Plus), "HDR10+");
        assert_eq!(range_label(&RangeRoute::Hlg), "HLG");
        let dv = |source, output, hdr10_plus| RangeRoute::DolbyVision {
            source,
            output,
            hdr10_plus,
        };
        assert_eq!(
            range_label(&dv(dovi(5, 0), dovi(5, 0), false)),
            "杜比视界 P5"
        );
        assert_eq!(
            range_label(&dv(dovi(8, 1), dovi(8, 1), true)),
            "杜比视界 P8.1 + HDR10+"
        );
        assert_eq!(
            range_label(&dv(dovi(7, 6), dovi(8, 1), false)),
            "杜比视界 P7 → P8.1"
        );
    }

    fn candidate(quality: u8, min_score: f64, size_ratio: f64) -> RecommendCandidate {
        RecommendCandidate {
            preset: Some("medium".into()),
            quality,
            min_score,
            scores: vec![min_score],
            video_bytes: 1000,
            size_ratio,
            bitrate_bps: 1e6,
        }
    }

    #[test]
    fn the_strategy_picks_among_the_candidates() {
        use CandidateStrategy::*;
        let three = [
            candidate(30, 95.2, 0.30),
            candidate(26, 96.5, 0.45),
            candidate(22, 97.8, 0.60),
        ];
        let quality = |list: &[RecommendCandidate], s| match judge(list, s, 5.0) {
            Verdict::Transcode(c) => c.quality,
            other => panic!("{other:?}"),
        };
        assert_eq!(quality(&three, Cheapest), 30);
        assert_eq!(quality(&three, Balanced), 26);
        assert_eq!(quality(&three, Safest), 22);
        // Of two, 折中 leans to the safer one.
        let two = [three[0].clone(), three[2].clone()];
        assert_eq!(quality(&two, Balanced), 22);
        let one = [three[1].clone()];
        for s in [Cheapest, Balanced, Safest] {
            assert_eq!(quality(&one, s), 26);
        }
        assert_eq!(judge(&[], Cheapest, 5.0), Verdict::NoCandidate);
    }

    #[test]
    fn a_candidate_saving_less_than_the_threshold_transcodes_nothing() {
        let c = candidate(24, 95.5, 0.96);
        match judge(std::slice::from_ref(&c), CandidateStrategy::Cheapest, 5.0) {
            Verdict::NoGain {
                candidate,
                saved_pct,
            } => {
                assert_eq!(candidate, c);
                assert!((saved_pct - 4.0).abs() < 1e-9, "{saved_pct}");
            }
            other => panic!("{other:?}"),
        }
        // Exactly at the threshold is enough.
        let c = candidate(24, 95.5, 0.95);
        assert!(matches!(
            judge(&[c], CandidateStrategy::Cheapest, 5.0),
            Verdict::Transcode(_)
        ));
    }

    #[test]
    fn the_fingerprint_ignores_the_quality_only() {
        use fncompress_core::encoder::Encoder;
        let base = Profile {
            encoder: Encoder::Libx265,
            quality: 24,
            preset: Some("slow".into()),
            ..Default::default()
        };
        let opts = GroupRecommend::default();
        let fp = opts.fingerprint(&base);
        let other_quality = Profile {
            quality: 30,
            ..base.clone()
        };
        assert_eq!(opts.fingerprint(&other_quality), fp);
        // Not the profile's own fingerprint: those attempts are separate.
        assert_ne!(fp, base.fingerprint());
        let changed = [
            opts.fingerprint(&Profile {
                preset: Some("fast".into()),
                ..base.clone()
            }),
            GroupRecommend {
                target_vmaf: 93.0,
                ..opts
            }
            .fingerprint(&base),
            GroupRecommend {
                strategy: CandidateStrategy::Safest,
                ..opts
            }
            .fingerprint(&base),
        ];
        for c in changed {
            assert_ne!(c, fp);
        }
    }

    #[test]
    fn a_group_samples_by_bitrate_with_the_base_preset_only() {
        use fncompress_core::encoder::Encoder;
        let opts = GroupRecommend {
            target_vmaf: 93.0,
            strategy: CandidateStrategy::Balanced,
        };
        let x265 = Profile {
            encoder: Encoder::Libx265,
            preset: Some("slow".into()),
            ..Default::default()
        };
        let r = opts.request(&x265);
        assert_eq!(r.target_vmaf, 93.0);
        assert_eq!(
            r.samples,
            SampleSpec::Auto {
                method: AutoMethod::Bitrate,
                count: 4,
                secs: 10.0
            }
        );
        assert_eq!(r.presets_for(&x265), Ok(vec![Some("slow".to_string())]));
        // Without a preset in the profile, the encoder's default.
        let plain = Profile {
            preset: None,
            ..x265
        };
        assert_eq!(
            opts.request(&plain).presets_for(&plain),
            Ok(vec![Some("medium".to_string())])
        );
        let vaapi = Profile {
            encoder: Encoder::HevcVaapi,
            preset: None,
            ..Default::default()
        };
        assert_eq!(opts.request(&vaapi).presets_for(&vaapi), Ok(vec![None]));
        assert!(GroupRecommend {
            target_vmaf: 0.0,
            ..opts
        }
        .validate()
        .is_err());
        assert!(opts.validate().is_ok());
    }

    #[test]
    fn files_group_by_directory_resolution_and_range() {
        const HD: (u32, u32) = (1920, 1080);
        const UHD: (u32, u32) = (3840, 2160);
        let groups = group_files(vec![
            facts("/m/A/S02/e1.mkv", HD, "SDR", Some(4_000_000)),
            facts("/m/A/S01/e2.mkv", HD, "SDR", Some(9_000_000)),
            facts("/m/A/S01/e1.mkv", HD, "SDR", Some(5_000_000)),
            facts("/m/A/S01/sp.mkv", UHD, "HDR10", Some(30_000_000)),
            facts("/m/A/S01/e3.mkv", HD, "HDR10", None),
            facts("/m/loose.mkv", HD, "SDR", None),
        ]);
        let summary: Vec<_> = groups
            .iter()
            .map(|g| {
                (
                    g.dir.clone(),
                    (g.width, g.height),
                    g.range.as_str(),
                    g.representative.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("/m".into(), HD, "SDR", "/m/loose.mkv".into()),
                ("/m/A/S01".into(), UHD, "HDR10", "/m/A/S01/sp.mkv".into()),
                ("/m/A/S01".into(), HD, "HDR10", "/m/A/S01/e3.mkv".into()),
                ("/m/A/S01".into(), HD, "SDR", "/m/A/S01/e2.mkv".into()),
                ("/m/A/S02".into(), HD, "SDR", "/m/A/S02/e1.mkv".into()),
            ]
        );
        assert_eq!(
            groups[3].files,
            paths(&["/m/A/S01/e1.mkv", "/m/A/S01/e2.mkv"])
        );
        assert_eq!(groups[3].bitrate, Some(9_000_000));
    }

    #[test]
    fn a_file_with_a_known_bitrate_represents_before_one_without() {
        let groups = group_files(vec![
            facts("/m/a.mkv", (1280, 720), "SDR", None),
            facts("/m/b.mkv", (1280, 720), "SDR", Some(1)),
        ]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].representative, PathBuf::from("/m/b.mkv"));
    }
}
