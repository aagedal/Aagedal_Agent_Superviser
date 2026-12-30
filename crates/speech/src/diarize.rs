//! Pure-Rust acoustic speaker diarization for 16 kHz mono speech segments.
//!
//! Extracts per-segment voiceprint embeddings (pre-emphasized Hann frames, 512-point radix-2 FFT,
//! 26-band Mel filterbank, 13 MFCCs mean+std, voiced pitch F0, and spectral centroid/rolloff),
//! applies recording-level cepstral mean/variance normalization (CMVN) to strip room/mic coloration,
//! and clusters segments via average-linkage agglomerative cosine clustering.
//!
//! Runs completely offline with zero external model downloads (~5–30 ms for a 1-hour meeting).

use std::f32::consts::PI;
use std::sync::LazyLock;

use crate::engine::{SpeakerChannel, TranscriptSegment};

static MEL_FILTERBANK: LazyLock<Vec<Vec<(usize, f32)>>> = LazyLock::new(build_mel_filterbank);
static HANN_WINDOW: LazyLock<[f32; FRAME_LEN]> = LazyLock::new(build_hann_window);
static DCT_MATRIX: LazyLock<[[f32; NUM_MEL_FILTERS]; NUM_MFCC]> = LazyLock::new(|| {
    let mut dct = [[0.0f32; NUM_MEL_FILTERS]; NUM_MFCC];
    let scale = (2.0 / NUM_MEL_FILTERS as f32).sqrt();
    for (c, row) in dct.iter_mut().enumerate() {
        let k = (c + 1) as f32;
        for (m, val) in row.iter_mut().enumerate() {
            *val = scale * (PI * k * (m as f32 + 0.5) / NUM_MEL_FILTERS as f32).cos();
        }
    }
    dct
});

const SAMPLE_RATE: f32 = 16_000.0;
const FRAME_LEN: usize = 400; // 25 ms at 16 kHz
const FRAME_HOP: usize = 160; // 10 ms at 16 kHz
const FFT_SIZE: usize = 512;
const NUM_MEL_FILTERS: usize = 26;
const NUM_MFCC: usize = 13; // c1..=c13 (excluding c0 energy)
const EMBED_DIM: usize = NUM_MFCC * 2 + 4; // 13 mean + 13 std + pitch_mean + pitch_std + centroid + rolloff

/// Absolute floor on the mean silhouette of a speaker split, on top of beating the shuffled
/// baseline by [`NULL_SILHOUETTE_MARGIN`]; distinct voices form tight, separated clusters.
const DEFAULT_MIN_SILHOUETTE: f32 = 0.2;

/// Configuration for acoustic speaker diarization.
#[derive(Debug, Clone)]
pub struct DiarizationConfig {
    /// Optional upper bound on distinct speakers (`None` = automatic up to 6).
    pub max_speakers: Option<usize>,
    /// Minimum mean silhouette score (cosine distance on CMVN-normalized embeddings) a split into
    /// two or more speakers must reach; below it the recording counts as a single speaker.
    /// Higher values need more distinct voices before splitting.
    pub min_silhouette: f32,
    /// Prefix used for generated speaker labels (e.g. `"Speaker"` -> `"Speaker 1"` or
    /// `"Other"` -> `"Other 1"`).
    pub label_prefix: String,
    /// When `true` and only 1 speaker cluster is detected, leave `speaker_label` as `None`
    /// so single-speaker / 1:1 tracks keep their clean default channel label (e.g. `"Other"`).
    pub preserve_single_speaker: bool,
}

impl Default for DiarizationConfig {
    fn default() -> Self {
        Self {
            max_speakers: None,
            min_silhouette: DEFAULT_MIN_SILHOUETTE,
            label_prefix: "Speaker".to_string(),
            preserve_single_speaker: false,
        }
    }
}

/// Summary returned by [`diarize_segments`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiarizationSummary {
    /// Number of distinct speaker clusters assigned (0 if no segments were eligible).
    pub speaker_count: usize,
}

/// Assigns speaker labels (`Speaker 1`, `Speaker 2`, ... or `Other 1`, `Other 2`, ...) onto
/// `segments` whose `speaker` matches `target_channel` (or all segments when `target_channel`
/// is `None`), using the corresponding 16 kHz mono audio in `samples_16k`.
pub fn diarize_segments(
    samples_16k: &[f32],
    segments: &mut [TranscriptSegment],
    target_channel: Option<SpeakerChannel>,
    config: &DiarizationConfig,
) -> DiarizationSummary {
    let indices: Vec<usize> = segments
        .iter()
        .enumerate()
        .filter(|(_, s)| target_channel.is_none_or(|ch| s.speaker == ch))
        .map(|(i, _)| i)
        .collect();

    if indices.len() < 2 || samples_16k.len() < FRAME_LEN {
        return DiarizationSummary {
            speaker_count: usize::from(!indices.is_empty()),
        };
    }

    let mel_fb = &*MEL_FILTERBANK;
    let hann = &*HANN_WINDOW;

    // Extract raw acoustic embeddings for every eligible segment.
    let mut raw_embeddings: Vec<Option<[f32; EMBED_DIM]>> = Vec::with_capacity(indices.len());
    let mut active_frames_counts: Vec<usize> = Vec::with_capacity(indices.len());

    for &seg_idx in &indices {
        let seg = &segments[seg_idx];
        let start = ((seg.start_secs.max(0.0) * SAMPLE_RATE).floor() as usize).min(samples_16k.len());
        let mut end = ((seg.end_secs.max(seg.start_secs) * SAMPLE_RATE).ceil() as usize)
            .min(samples_16k.len());
        // If segment timestamps are zero/collapsed, approximate a short window around start.
        if end <= start + FRAME_LEN && start + FRAME_LEN <= samples_16k.len() {
            end = (start + 16_000).min(samples_16k.len());
        }
        if end.saturating_sub(start) < FRAME_LEN {
            raw_embeddings.push(None);
            active_frames_counts.push(0);
            continue;
        }
        let slice = &samples_16k[start..end];
        let (emb, active_frames) = extract_segment_embedding(slice, hann, mel_fb);
        raw_embeddings.push(emb);
        active_frames_counts.push(active_frames);
    }

    // Segments with at least 12 active speech frames (~120ms+ of speech) drive clustering;
    // very short interjections attach to the best cluster afterward.
    // Cap the core set used for O(N^2) agglomerative clustering so multi-hour meetings with
    // tens of thousands of VAD segments never allocate hundreds of megabytes for `sim_mat`;
    // the nearest-centroid pass below assigns all remaining segments in O(N * K).
    const MAX_CORE_SEGMENTS: usize = 2_048;
    let mut core_positions: Vec<usize> = Vec::new();
    for (pos, (emb, &frames)) in raw_embeddings.iter().zip(&active_frames_counts).enumerate() {
        if emb.is_some() && frames >= 12 {
            core_positions.push(pos);
        }
    }
    if core_positions.len() > MAX_CORE_SEGMENTS {
        core_positions.sort_by(|&a, &b| {
            active_frames_counts[b]
                .cmp(&active_frames_counts[a])
                .then_with(|| a.cmp(&b))
        });
        core_positions.truncate(MAX_CORE_SEGMENTS);
        core_positions.sort_unstable();
    }

    if core_positions.len() < 2 {
        return apply_single_or_none(segments, &indices, config);
    }

    // Compute recording-wide mean and std across core segments for CMVN standardization.
    // Check raw inter-segment spread first: if all segments are nearly identical acoustically
    // (a single consistent speaker), avoid amplifying noise via z-score normalization.
    let (mean, std) = compute_mean_std(&raw_embeddings, &core_positions);
    let max_raw_spread = max_pairwise_raw_distance(&raw_embeddings, &core_positions);
    if max_raw_spread < 1.35 {
        return apply_single_or_none(segments, &indices, config);
    }

    let norm_embeddings: Vec<Option<[f32; EMBED_DIM]>> = raw_embeddings
        .iter()
        .map(|opt| opt.map(|v| standardize_and_l2_normalize(&v, &mean, &std)))
        .collect();

    let max_k = config.max_speakers.unwrap_or(6).clamp(1, 12);
    if max_k == 1 {
        return apply_single_or_none(segments, &indices, config);
    }

    let core_norm: Vec<[f32; EMBED_DIM]> = core_positions
        .iter()
        .filter_map(|&p| norm_embeddings[p])
        .collect();
    let cuts = agglomerative_cuts(&core_norm, max_k);
    // Any cut of a merge tree finds some structure even in one voice, and more so with more
    // clusters and fewer segments, so score each cut against the same clustering of embeddings
    // whose dimensions were shuffled independently across segments. That keeps each feature's
    // spread but removes the correlated shifts (pitch, formants, timbre moving together) that a
    // second voice produces. Pick the cut that beats its own baseline by the most.
    let core_raw: Vec<[f32; EMBED_DIM]> = core_positions
        .iter()
        .filter_map(|&p| raw_embeddings[p])
        .collect();
    let null = permutation_null_silhouettes(&core_raw, &mean, &std, max_k);
    let min_silhouette = config.min_silhouette.clamp(-1.0, 1.0);
    let best = cuts
        .into_iter()
        .filter(|cut| cut.score >= min_silhouette)
        .map(|cut| {
            let excess = cut.score - null.get(cut.clusters.len()).copied().unwrap_or(0.0);
            (excess, cut)
        })
        .filter(|(excess, _)| *excess >= NULL_SILHOUETTE_MARGIN)
        .max_by(|a, b| a.0.total_cmp(&b.0));
    let Some((excess, best)) = best else {
        return apply_single_or_none(segments, &indices, config);
    };
    tracing::debug!(
        "diarization: {} speakers, silhouette {:.3} ({excess:.3} over shuffled baseline)",
        best.clusters.len(),
        best.score
    );
    let local_clusters = best.clusters;
    let mut clusters: Vec<Vec<usize>> = local_clusters
        .into_iter()
        .map(|c| c.into_iter().map(|i| core_positions[i]).collect())
        .collect();

    // Order clusters chronologically by earliest segment start time.
    clusters.sort_by(|a, b| {
        let ta = a
            .iter()
            .map(|&p| segments[indices[p]].start_secs)
            .fold(f32::INFINITY, f32::min);
        let tb = b
            .iter()
            .map(|&p| segments[indices[p]].start_secs)
            .fold(f32::INFINITY, f32::min);
        ta.total_cmp(&tb)
    });

    if clusters.len() <= 1 {
        return apply_single_or_none(segments, &indices, config);
    }

    // Compute L2-normalized centroid for each cluster to assign short/unclustered segments.
    let centroids: Vec<[f32; EMBED_DIM]> = clusters
        .iter()
        .map(|members| cluster_centroid(members, &norm_embeddings))
        .collect();

    let mut pos_to_cluster: Vec<Option<usize>> = vec![None; indices.len()];
    for (cid, members) in clusters.iter().enumerate() {
        for &p in members {
            pos_to_cluster[p] = Some(cid);
        }
    }

    // Assign short segments with an embedding to their closest centroid; otherwise inherit neighbor.
    for p in 0..indices.len() {
        if pos_to_cluster[p].is_some() {
            continue;
        }
        if let Some(ref emb) = norm_embeddings[p] {
            let best_cid = centroids
                .iter()
                .enumerate()
                .max_by(|(_, c1), (_, c2)| {
                    cosine_dot(emb, c1).total_cmp(&cosine_dot(emb, c2))
                })
                .map(|(cid, _)| cid)
                .unwrap_or(0);
            pos_to_cluster[p] = Some(best_cid);
        } else {
            // Inherit nearest preceding or following assigned cluster.
            let neighbor = (0..p)
                .rev()
                .find_map(|k| pos_to_cluster[k])
                .or_else(|| ((p + 1)..indices.len()).find_map(|k| pos_to_cluster[k]))
                .unwrap_or(0);
            pos_to_cluster[p] = Some(neighbor);
        }
    }

    let prefix = if config.label_prefix.trim().is_empty() {
        "Speaker"
    } else {
        config.label_prefix.trim()
    };

    for (pos, &seg_idx) in indices.iter().enumerate() {
        let cid = pos_to_cluster[pos].unwrap_or(0);
        segments[seg_idx].speaker_label = Some(format!("{prefix} {}", cid + 1));
    }

    DiarizationSummary {
        speaker_count: clusters.len(),
    }
}

/// One cut of the merge tree: its clusters (indices into the clustered embeddings) and their
/// mean silhouette.
struct ClusterCut {
    score: f32,
    clusters: Vec<Vec<usize>>,
}

/// Average-linkage agglomerative clustering of L2-normalized `embs` by cosine similarity,
/// returning every cut with 2..=`max_k` clusters scored by mean silhouette (empty with fewer
/// than three points).
fn agglomerative_cuts(embs: &[[f32; EMBED_DIM]], max_k: usize) -> Vec<ClusterCut> {
    let n = embs.len();
    if n < 3 || max_k < 2 {
        return Vec::new();
    }
    // Precomputed pairwise similarities with Lance-Williams updates:
    //   sim(A ∪ B, C) = (|A| * sim(A, C) + |B| * sim(B, C)) / (|A| + |B|)
    let mut point_sim = vec![1.0f32; n * n];
    for i in 0..n {
        for j in (i + 1)..n {
            let s = cosine_dot(&embs[i], &embs[j]);
            point_sim[i * n + j] = s;
            point_sim[j * n + i] = s;
        }
    }
    let mut sim_mat = point_sim.clone();
    let mut active = vec![true; n];
    let mut active_count = n;
    let mut members: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
    // Track each active cluster's current best partner so each merge scans O(N) instead of O(N^2).
    let mut best_partner: Vec<(usize, f32)> = vec![(usize::MAX, f32::NEG_INFINITY); n];
    let recompute_best = |idx: usize, active: &[bool], sim_mat: &[f32], best_partner: &mut [(usize, f32)]| {
        let row = &sim_mat[idx * n..(idx + 1) * n];
        let mut best = (usize::MAX, f32::NEG_INFINITY);
        for (j, &is_act) in active.iter().enumerate() {
            if is_act && j != idx && row[j] > best.1 {
                best = (j, row[j]);
            }
        }
        best_partner[idx] = best;
    };
    for i in 0..n {
        recompute_best(i, &active, &sim_mat, &mut best_partner);
    }

    let mut cuts = Vec::new();
    while active_count > 2 {
        let mut best_a = usize::MAX;
        let mut best_b = usize::MAX;
        let mut best_sim = f32::NEG_INFINITY;
        for i in 0..n {
            if !active[i] {
                continue;
            }
            let (j, s) = best_partner[i];
            if j != usize::MAX && active[j] && s > best_sim {
                best_sim = s;
                best_a = i.min(j);
                best_b = i.max(j);
            }
        }
        if best_a == usize::MAX {
            break;
        }
        let ca = members[best_a].len() as f32;
        let cb = members[best_b].len() as f32;
        let moved = std::mem::take(&mut members[best_b]);
        members[best_a].extend(moved);
        active[best_b] = false;
        active_count -= 1;
        for c in 0..n {
            if !active[c] || c == best_a {
                continue;
            }
            let new_sim = (ca * sim_mat[best_a * n + c] + cb * sim_mat[best_b * n + c]) / (ca + cb);
            sim_mat[best_a * n + c] = new_sim;
            sim_mat[c * n + best_a] = new_sim;
            let (partner_c, partner_sim) = best_partner[c];
            if partner_c == best_a || partner_c == best_b {
                recompute_best(c, &active, &sim_mat, &mut best_partner);
            } else if new_sim > partner_sim {
                best_partner[c] = (best_a, new_sim);
            }
        }
        recompute_best(best_a, &active, &sim_mat, &mut best_partner);

        if active_count <= max_k {
            let clusters: Vec<Vec<usize>> = members
                .iter()
                .enumerate()
                .filter(|&(i, _)| active[i])
                .map(|(_, m)| m.clone())
                .collect();
            let score = mean_silhouette(&clusters, &point_sim, n);
            cuts.push(ClusterCut { score, clusters });
        }
    }
    cuts
}

/// Mean silhouette of `clusters` (indices into the `n`×`n` similarity matrix `point_sim`), with
/// cosine distance `1 - sim`. Singletons score 0, so one odd segment never reads as a speaker.
fn mean_silhouette(clusters: &[Vec<usize>], point_sim: &[f32], n: usize) -> f32 {
    let dist = |i: usize, j: usize| 1.0 - point_sim[i * n + j];
    let mut total = 0.0f32;
    let mut count = 0usize;
    for (ci, own) in clusters.iter().enumerate() {
        for &i in own {
            count += 1;
            if own.len() < 2 {
                continue;
            }
            let a = own.iter().filter(|&&j| j != i).map(|&j| dist(i, j)).sum::<f32>()
                / (own.len() - 1) as f32;
            let b = clusters
                .iter()
                .enumerate()
                .filter(|(cj, other)| *cj != ci && !other.is_empty())
                .map(|(_, other)| other.iter().map(|&j| dist(i, j)).sum::<f32>() / other.len() as f32)
                .fold(f32::INFINITY, f32::min);
            let denom = a.max(b);
            if denom > 0.0 && b.is_finite() {
                total += (b - a) / denom;
            }
        }
    }
    if count == 0 { 0.0 } else { total / count as f32 }
}

/// Permutation rounds used to estimate the silhouette that structureless embeddings reach.
const NULL_PERMUTATIONS: usize = 12;
/// Largest segment count the permutation null runs on; bigger recordings use a sample, which
/// overstates the null slightly (fewer points overfit more) and so errs toward fewer speakers.
const NULL_MAX_POINTS: usize = 320;
/// How far above the shuffled baseline for the same cluster count a real split must score.
/// Calibrated on a real one-voice mic recording (best cut 0.14 above baseline) against copies
/// with alternate turns pitch/formant-shifted into other voices (0.18–0.29 above baseline).
const NULL_SILHOUETTE_MARGIN: f32 = 0.15;

/// Mean silhouette per cluster count (index = k) over embeddings with each dimension shuffled
/// independently across segments (deterministic seed): what [`agglomerative_cuts`] scores when
/// there are no speakers to find.
fn permutation_null_silhouettes(
    raw: &[[f32; EMBED_DIM]],
    mean: &[f32; EMBED_DIM],
    std: &[f32; EMBED_DIM],
    max_k: usize,
) -> Vec<f32> {
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    let sample: Vec<[f32; EMBED_DIM]> = if raw.len() > NULL_MAX_POINTS {
        let step = raw.len() as f32 / NULL_MAX_POINTS as f32;
        (0..NULL_MAX_POINTS).map(|i| raw[(i as f32 * step) as usize]).collect()
    } else {
        raw.to_vec()
    };
    let mut totals = vec![0.0f32; max_k + 1];
    let mut runs = vec![0usize; max_k + 1];
    for _ in 0..NULL_PERMUTATIONS {
        let mut shuffled = sample.clone();
        for d in 0..EMBED_DIM {
            for i in (1..shuffled.len()).rev() {
                let j = rng.below(i + 1);
                let tmp = shuffled[i][d];
                shuffled[i][d] = shuffled[j][d];
                shuffled[j][d] = tmp;
            }
        }
        let normed: Vec<[f32; EMBED_DIM]> = shuffled
            .iter()
            .map(|v| standardize_and_l2_normalize(v, mean, std))
            .collect();
        for cut in agglomerative_cuts(&normed, max_k) {
            let k = cut.clusters.len();
            if k <= max_k {
                totals[k] += cut.score;
                runs[k] += 1;
            }
        }
    }
    totals
        .iter()
        .zip(&runs)
        .map(|(&t, &r)| if r == 0 { 0.0 } else { t / r as f32 })
        .collect()
}

struct XorShift(u64);

impl XorShift {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
}

fn apply_single_or_none(
    segments: &mut [TranscriptSegment],
    indices: &[usize],
    config: &DiarizationConfig,
) -> DiarizationSummary {
    if !config.preserve_single_speaker {
        let prefix = if config.label_prefix.trim().is_empty() {
            "Speaker"
        } else {
            config.label_prefix.trim()
        };
        let label = format!("{prefix} 1");
        for &seg_idx in indices {
            segments[seg_idx].speaker_label = Some(label.clone());
        }
    }
    DiarizationSummary {
        speaker_count: usize::from(!indices.is_empty()),
    }
}

fn build_hann_window() -> [f32; FRAME_LEN] {
    let mut w = [0.0f32; FRAME_LEN];
    let denom = (FRAME_LEN - 1) as f32;
    for (i, slot) in w.iter_mut().enumerate() {
        *slot = 0.5 - 0.5 * (2.0 * PI * (i as f32) / denom).cos();
    }
    w
}

fn hz_to_mel(hz: f32) -> f32 {
    2595.0 * (1.0 + hz / 700.0).log10()
}

fn mel_to_hz(mel: f32) -> f32 {
    700.0 * (10.0f32.powf(mel / 2595.0) - 1.0)
}

fn build_mel_filterbank() -> Vec<Vec<(usize, f32)>> {
    let n_bins = FFT_SIZE / 2 + 1;
    let f_min = 80.0f32;
    let f_max = 7600.0f32;
    let mel_min = hz_to_mel(f_min);
    let mel_max = hz_to_mel(f_max);

    let mut bin_points = Vec::with_capacity(NUM_MEL_FILTERS + 2);
    for i in 0..(NUM_MEL_FILTERS + 2) {
        let mel = mel_min + (mel_max - mel_min) * (i as f32) / ((NUM_MEL_FILTERS + 1) as f32);
        let hz = mel_to_hz(mel);
        let bin = ((FFT_SIZE as f32 + 1.0) * hz / SAMPLE_RATE).floor() as usize;
        bin_points.push(bin.min(n_bins - 1));
    }

    let mut bank = Vec::with_capacity(NUM_MEL_FILTERS);
    for m in 1..=NUM_MEL_FILTERS {
        let left = bin_points[m - 1];
        let center = bin_points[m].max(left + 1).min(n_bins - 1);
        let right = bin_points[m + 1].max(center + 1).min(n_bins - 1);
        let mut weights = Vec::new();
        for k in left..=right {
            let w = if k < center {
                (k - left) as f32 / (center - left).max(1) as f32
            } else if k == center {
                1.0
            } else {
                (right - k) as f32 / (right - center).max(1) as f32
            };
            if w > 0.0 {
                weights.push((k, w));
            }
        }
        bank.push(weights);
    }
    bank
}

fn extract_segment_embedding(
    samples: &[f32],
    hann: &[f32; FRAME_LEN],
    mel_fb: &[Vec<(usize, f32)>],
) -> (Option<[f32; EMBED_DIM]>, usize) {
    if samples.len() < FRAME_LEN {
        return (None, 0);
    }

    // Pass 1: frame RMS to compute an adaptive active-speech energy threshold.
    let mut frame_starts = Vec::new();
    let mut frame_rms = Vec::new();
    let mut pos = 0usize;
    while pos + FRAME_LEN <= samples.len() {
        let frame = &samples[pos..pos + FRAME_LEN];
        let mut sum_sq = 0.0f32;
        for &s in frame {
            if s.is_finite() {
                sum_sq += s * s;
            }
        }
        let rms = (sum_sq / FRAME_LEN as f32).sqrt();
        frame_starts.push(pos);
        frame_rms.push(rms);
        pos += FRAME_HOP;
    }

    if frame_rms.is_empty() {
        return (None, 0);
    }

    let mut sorted_rms = frame_rms.clone();
    let p85_idx = ((sorted_rms.len() - 1) * 85) / 100;
    let (_, &mut p85, _) = sorted_rms.select_nth_unstable_by(p85_idx, f32::total_cmp);
    let energy_floor = (p85 * 0.18).max(0.004);

    let dct = &*DCT_MATRIX;

    let mut mfcc_sum = [0.0f64; NUM_MFCC];
    let mut mfcc_sq_sum = [0.0f64; NUM_MFCC];
    let mut pitch_sum = 0.0f64;
    let mut pitch_sq_sum = 0.0f64;
    let mut pitch_count = 0usize;
    let mut centroid_sum = 0.0f64;
    let mut rolloff_sum = 0.0f64;
    let mut active_count = 0usize;

    let mut re = [0.0f32; FFT_SIZE];
    let mut im = [0.0f32; FFT_SIZE];
    let mut power = [0.0f32; FFT_SIZE / 2 + 1];
    let mut log_mel = [0.0f32; NUM_MEL_FILTERS];

    for (&start, &rms) in frame_starts.iter().zip(&frame_rms) {
        if rms < energy_floor {
            continue;
        }
        let frame = &samples[start..start + FRAME_LEN];

        // Pre-emphasis + Hann window into FFT buffer.
        re.fill(0.0);
        im.fill(0.0);
        let mut prev = 0.0f32;
        for i in 0..FRAME_LEN {
            let x = if frame[i].is_finite() { frame[i] } else { 0.0 };
            let pe = x - 0.97 * prev;
            prev = x;
            re[i] = pe * hann[i];
        }

        fft_radix2(&mut re, &mut im);

        let mut total_power = 0.0f32;
        let mut weighted_freq = 0.0f32;
        for k in 0..=(FFT_SIZE / 2) {
            let p = re[k] * re[k] + im[k] * im[k];
            power[k] = p;
            total_power += p;
            weighted_freq += p * (k as f32);
        }
        if total_power <= 1e-12 {
            continue;
        }

        // Spectral centroid & 85% spectral rolloff (normalized to 0..1 of Nyquist).
        let nyquist_bins = (FFT_SIZE / 2) as f32;
        let centroid = (weighted_freq / total_power) / nyquist_bins;
        let roll_target = total_power * 0.85;
        let mut acc = 0.0f32;
        let mut roll_bin = FFT_SIZE / 2;
        for (k, &p) in power.iter().enumerate() {
            acc += p;
            if acc >= roll_target {
                roll_bin = k;
                break;
            }
        }
        let rolloff = (roll_bin as f32) / nyquist_bins;
        centroid_sum += f64::from(centroid);
        rolloff_sum += f64::from(rolloff);

        // Mel filterbank energies -> log -> DCT-II MFCCs (c1..=c13).
        for (m, weights) in mel_fb.iter().enumerate() {
            let mut e = 0.0f32;
            for &(k, w) in weights {
                e += power[k] * w;
            }
            log_mel[m] = e.max(1e-10).ln();
        }
        for c in 0..NUM_MFCC {
            let mut v = 0.0f32;
            for m in 0..NUM_MEL_FILTERS {
                v += dct[c][m] * log_mel[m];
            }
            let vd = f64::from(v);
            mfcc_sum[c] += vd;
            mfcc_sq_sum[c] += vd * vd;
        }

        // Autocorrelation pitch (F0 in 75..380 Hz => lags 42..213 at 16 kHz).
        if let Some(f0_hz) = estimate_frame_pitch_hz(frame) {
            let log_f0 = f64::from(f0_hz.ln());
            pitch_sum += log_f0;
            pitch_sq_sum += log_f0 * log_f0;
            pitch_count += 1;
        }

        active_count += 1;
    }

    if active_count < 4 {
        return (None, active_count);
    }

    let n = active_count as f64;
    let mut emb = [0.0f32; EMBED_DIM];
    for c in 0..NUM_MFCC {
        let mean = mfcc_sum[c] / n;
        let var = (mfcc_sq_sum[c] / n - mean * mean).max(0.0);
        emb[c] = mean as f32;
        emb[NUM_MFCC + c] = (var.sqrt() * 0.5) as f32;
    }
    if pitch_count >= 3 {
        let pn = pitch_count as f64;
        let p_mean = pitch_sum / pn;
        let p_var = (pitch_sq_sum / pn - p_mean * p_mean).max(0.0);
        // Scale log-pitch so a 1-octave pitch difference carries weight comparable to MFCC shifts.
        emb[NUM_MFCC * 2] = (p_mean * 4.0) as f32;
        emb[NUM_MFCC * 2 + 1] = (p_var.sqrt() * 2.0) as f32;
    } else {
        emb[NUM_MFCC * 2] = (150.0f32.ln()) * 4.0;
        emb[NUM_MFCC * 2 + 1] = 0.0;
    }
    emb[NUM_MFCC * 2 + 2] = ((centroid_sum / n) * 6.0) as f32;
    emb[NUM_MFCC * 2 + 3] = ((rolloff_sum / n) * 6.0) as f32;

    (Some(emb), active_count)
}

fn estimate_frame_pitch_hz(frame: &[f32]) -> Option<f32> {
    // Lag 42 (~381 Hz) to Lag 213 (~75 Hz).
    const MIN_LAG: usize = 42;
    const MAX_LAG: usize = 213;
    let n = frame.len();
    if n <= MAX_LAG {
        return None;
    }

    let mut all_finite = true;
    let mut energy = 0.0f32;
    for &s in frame {
        if s.is_finite() {
            energy += s * s;
        } else {
            all_finite = false;
        }
    }
    if energy <= 1e-6 {
        return None;
    }

    let mut best_lag = 0usize;
    let mut best_corr = 0.0f32;

    if all_finite {
        // Precompute `f64` prefix sums of squared samples so `e1` and `e2` are O(1) per lag
        // without `f32` cancellation loss or `s * s` overflow, while the inner dot-product loop
        // stays branchless and SIMD-friendly.
        let mut prefix_sq = [0.0f64; FRAME_LEN + 1];
        let use_stack = n <= FRAME_LEN;
        let mut heap_prefix;
        let prefix: &mut [f64] = if use_stack {
            &mut prefix_sq[..=n]
        } else {
            heap_prefix = vec![0.0f64; n + 1];
            &mut heap_prefix
        };
        let mut acc = 0.0f64;
        for (i, &s) in frame.iter().enumerate() {
            let sf = s as f64;
            acc += sf * sf;
            prefix[i + 1] = acc;
        }
        let total_sq = prefix[n];
        for lag in MIN_LAG..=MAX_LAG {
            let len = n - lag;
            let a = &frame[..len];
            let b = &frame[lag..lag + len];
            let mut num = 0.0f32;
            for i in 0..len {
                num += a[i] * b[i];
            }
            let e1 = prefix[len];
            let e2 = (total_sq - prefix[lag]).max(0.0);
            let denom = (e1 * e2).sqrt() as f32;
            if denom > 1e-8 {
                let norm = num / denom;
                if norm > best_corr {
                    best_corr = norm;
                    best_lag = lag;
                }
            }
        }
    } else {
        for lag in MIN_LAG..=MAX_LAG {
            let mut num = 0.0f32;
            let mut e1 = 0.0f32;
            let mut e2 = 0.0f32;
            let len = n - lag;
            for i in 0..len {
                let a = frame[i];
                let b = frame[i + lag];
                if !a.is_finite() || !b.is_finite() {
                    continue;
                }
                num += a * b;
                e1 += a * a;
                e2 += b * b;
            }
            let denom = (e1 * e2).sqrt();
            if denom > 1e-8 {
                let norm = num / denom;
                if norm > best_corr {
                    best_corr = norm;
                    best_lag = lag;
                }
            }
        }
    }

    if best_corr >= 0.45 && best_lag > 0 {
        Some(SAMPLE_RATE / best_lag as f32)
    } else {
        None
    }
}

/// In-place iterative radix-2 Cooley-Tukey FFT (`re.len() == im.len() == power of two`).
fn fft_radix2(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE]) {
    let n = FFT_SIZE;
    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let angle = -2.0 * PI / (len as f32);
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        let mut start = 0usize;
        while start < n {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for k in 0..half {
                let u_re = re[start + k];
                let u_im = im[start + k];
                let v_idx = start + k + half;
                let v_re = re[v_idx] * w_re - im[v_idx] * w_im;
                let v_im = re[v_idx] * w_im + im[v_idx] * w_re;
                re[start + k] = u_re + v_re;
                im[start + k] = u_im + v_im;
                re[v_idx] = u_re - v_re;
                im[v_idx] = u_im - v_im;
                let next_w_re = w_re * wlen_re - w_im * wlen_im;
                let next_w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_w_re;
                w_im = next_w_im;
            }
            start += len;
        }
        len <<= 1;
    }
}

fn compute_mean_std(
    raw: &[Option<[f32; EMBED_DIM]>],
    core_positions: &[usize],
) -> ([f32; EMBED_DIM], [f32; EMBED_DIM]) {
    let mut sum = [0.0f64; EMBED_DIM];
    let mut sq = [0.0f64; EMBED_DIM];
    let n = core_positions.len() as f64;
    for &p in core_positions {
        if let Some(v) = raw[p] {
            for d in 0..EMBED_DIM {
                let x = f64::from(v[d]);
                sum[d] += x;
                sq[d] += x * x;
            }
        }
    }
    let mut mean = [0.0f32; EMBED_DIM];
    let mut std = [1.0f32; EMBED_DIM];
    for d in 0..EMBED_DIM {
        let m = sum[d] / n;
        let var = (sq[d] / n - m * m).max(0.0);
        mean[d] = m as f32;
        std[d] = (var.sqrt() as f32).max(0.35);
    }
    (mean, std)
}

fn max_pairwise_raw_distance(
    raw: &[Option<[f32; EMBED_DIM]>],
    core_positions: &[usize],
) -> f32 {
    let mut max_d = 0.0f32;
    for i in 0..core_positions.len() {
        let Some(a) = raw[core_positions[i]] else {
            continue;
        };
        for &pos_j in &core_positions[(i + 1)..] {
            let Some(b) = raw[pos_j] else {
                continue;
            };
            let mut sum_sq = 0.0f32;
            for d in 0..EMBED_DIM {
                let diff = a[d] - b[d];
                sum_sq += diff * diff;
            }
            let dist = sum_sq.sqrt();
            if dist > max_d {
                max_d = dist;
            }
        }
    }
    max_d
}

fn standardize_and_l2_normalize(
    v: &[f32; EMBED_DIM],
    mean: &[f32; EMBED_DIM],
    std: &[f32; EMBED_DIM],
) -> [f32; EMBED_DIM] {
    let mut out = [0.0f32; EMBED_DIM];
    let mut norm_sq = 0.0f32;
    for d in 0..EMBED_DIM {
        let z = (v[d] - mean[d]) / std[d];
        out[d] = z;
        norm_sq += z * z;
    }
    let norm = norm_sq.sqrt();
    if norm > 1e-8 {
        for x in &mut out {
            *x /= norm;
        }
    }
    out
}

fn cosine_dot(a: &[f32; EMBED_DIM], b: &[f32; EMBED_DIM]) -> f32 {
    let mut dot = 0.0f32;
    for d in 0..EMBED_DIM {
        dot += a[d] * b[d];
    }
    dot
}

fn cluster_centroid(
    members: &[usize],
    embs: &[Option<[f32; EMBED_DIM]>],
) -> [f32; EMBED_DIM] {
    let mut c = [0.0f32; EMBED_DIM];
    let mut count = 0usize;
    for &m in members {
        if let Some(e) = embs[m].as_ref() {
            for d in 0..EMBED_DIM {
                c[d] += e[d];
            }
            count += 1;
        }
    }
    if count > 0 {
        let mut norm_sq = 0.0f32;
        for x in &mut c {
            *x /= count as f32;
            norm_sq += *x * *x;
        }
        let norm = norm_sq.sqrt();
        if norm > 1e-8 {
            for x in &mut c {
                *x /= norm;
            }
        }
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthesizes a voiced vowel-like signal with fundamental `f0` and three harmonic resonances.
    fn synth_voice(f0: f32, formants: [f32; 3], duration_secs: f32, phase_offset: f32) -> Vec<f32> {
        let n = (duration_secs * SAMPLE_RATE) as usize;
        let mut out = vec![0.0f32; n];
        for (i, slot) in out.iter_mut().enumerate() {
            let t = i as f32 / SAMPLE_RATE;
            let mut val = 0.0f32;
            // Sum harmonics weighted by Gaussian formant envelopes.
            for h in 1..=28 {
                let freq = f0 * h as f32;
                if freq >= 7500.0 {
                    break;
                }
                let mut env = 0.02f32;
                for &formant in &formants {
                    let bw = formant * 0.14 + 60.0;
                    let d = (freq - formant) / bw;
                    env += (-0.5 * d * d).exp();
                }
                val += env * (2.0 * PI * freq * t + phase_offset * h as f32).sin();
            }
            *slot = val * 0.08;
        }
        out
    }

    #[test]
    fn separates_two_distinct_voices_interleaved_across_segments() {
        let mut audio = Vec::new();
        let mut segments = Vec::new();

        // Interleave Speaker A (baritone, low F0 & formants) and Speaker B (soprano, higher F0 & formants).
        let turns = [
            (0, 115.0, [420.0, 1050.0, 2350.0], "First turn from A"),
            (1, 235.0, [740.0, 1950.0, 3100.0], "First turn from B"),
            (0, 118.0, [440.0, 1080.0, 2380.0], "Second turn from A"),
            (1, 240.0, [720.0, 1920.0, 3050.0], "Second turn from B"),
            (0, 112.0, [430.0, 1040.0, 2320.0], "Third turn from A"),
            (1, 230.0, [760.0, 1980.0, 3150.0], "Third turn from B"),
        ];

        let mut cursor_secs = 0.0f32;
        for (idx, &(_, f0, formants, text)) in turns.iter().enumerate() {
            let clip = synth_voice(f0, formants, 2.0, idx as f32 * 0.3);
            audio.extend_from_slice(&clip);
            segments.push(TranscriptSegment {
                start_secs: cursor_secs,
                end_secs: cursor_secs + 2.0,
                speaker: SpeakerChannel::File,
                speaker_label: None,
                text: text.to_string(),
            });
            cursor_secs += 2.0;
            // 0.25s silence gap between turns.
            audio.extend(std::iter::repeat_n(0.0f32, 4000));
            cursor_secs += 0.25;
        }

        let summary = diarize_segments(&audio, &mut segments, None, &DiarizationConfig::default());
        assert_eq!(summary.speaker_count, 2);
        assert_eq!(segments[0].speaker_label.as_deref(), Some("Speaker 1"));
        assert_eq!(segments[2].speaker_label.as_deref(), Some("Speaker 1"));
        assert_eq!(segments[4].speaker_label.as_deref(), Some("Speaker 1"));
        assert_eq!(segments[1].speaker_label.as_deref(), Some("Speaker 2"));
        assert_eq!(segments[3].speaker_label.as_deref(), Some("Speaker 2"));
        assert_eq!(segments[5].speaker_label.as_deref(), Some("Speaker 2"));
    }

    #[test]
    fn preserves_single_speaker_label_when_only_one_voice_is_present() {
        let mut audio = Vec::new();
        let mut segments = Vec::new();
        let mut cursor_secs = 0.0f32;
        for i in 0..4 {
            let clip = synth_voice(145.0, [520.0, 1350.0, 2550.0], 2.0, i as f32 * 0.2);
            audio.extend_from_slice(&clip);
            segments.push(TranscriptSegment {
                start_secs: cursor_secs,
                end_secs: cursor_secs + 2.0,
                speaker: SpeakerChannel::Other,
                speaker_label: None,
                text: format!("Line {i}"),
            });
            cursor_secs += 2.0;
        }

        let cfg = DiarizationConfig {
            label_prefix: "Other".to_string(),
            preserve_single_speaker: true,
            ..Default::default()
        };
        let summary = diarize_segments(&audio, &mut segments, Some(SpeakerChannel::Other), &cfg);
        assert_eq!(summary.speaker_count, 1);
        assert!(segments.iter().all(|s| s.speaker_label.is_none()));
    }
}
