//! Contiguous free-space planner.
//!
//! Given a volume cluster bitmap and the files that occupy it, produce a
//! relocation plan that frees `needed_clusters` in one run. Image files
//! (`.vhd`, `.rmd`, `.ima`, `.dsk`, `.iso`, `.vmdk`, `.vhdx`, `.img`) may be
//! parked temporarily, including in several free runs, but every plan is
//! rejected unless each moved image finishes as a single extent. Non-image
//! files prefer one run and may be split when that is the only way to clear
//! the window. No plan is returned unless replaying it on the bitmap proves
//! those end conditions, so a caller can refuse to touch disk when no such
//! plan exists.

use crate::core::size::format_bytes;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const IMAGE_EXTENSIONS: &[&str] = &["vhd", "rmd", "ima", "dsk", "iso", "vmdk", "vhdx", "img"];

/// `true` when `name` has an image extension, ignoring ASCII case.
pub fn is_image_file_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

/// Mark these file ids immovable.
///
/// A conversion pins its source image when that file lives on the destination
/// volume. The planner then treats its clusters as blocked and will not emit
/// a move for it. Other images may still move, but only when the finished plan
/// leaves every moved image in one fragment.
pub fn pin_source_files(files: &mut [VolumeFile], ids: &[u64]) {
    if ids.is_empty() {
        return;
    }
    for file in files.iter_mut() {
        if ids.contains(&file.id) {
            file.movable = false;
        }
    }
}

/// One allocated run of a file. `vcn` is the file's cluster offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileExtent {
    pub vcn: u64,
    pub lcn: u64,
    pub clusters: u64,
}

/// A file the planner may relocate. `id` is chosen by the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeFile {
    pub id: u64,
    pub name: String,
    pub extents: Vec<FileExtent>,
    pub movable: bool,
    pub is_image: bool,
}

impl VolumeFile {
    pub fn cluster_count(&self) -> u64 {
        self.extents.iter().map(|extent| extent.clusters).sum()
    }
}

/// Volume allocation map. Bit 1 is allocated, bit 0 is free, least-significant
/// bit of each word first. This matches `FSCTL_GET_VOLUME_BITMAP`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterBitmap {
    cluster_count: u64,
    words: Vec<u64>,
}

impl ClusterBitmap {
    pub fn new(cluster_count: u64) -> Self {
        let words = cluster_count.div_ceil(64) as usize;
        Self {
            cluster_count,
            words: vec![0; words],
        }
    }

    pub fn cluster_count(&self) -> u64 {
        self.cluster_count
    }

    /// Build a bitmap from Windows `VOLUME_BITMAP_BUFFER` bytes (LSB first).
    pub fn from_allocated_bits(cluster_count: u64, bytes: &[u8]) -> Self {
        let mut bitmap = Self::new(cluster_count);
        let words = cluster_count.div_ceil(64) as usize;
        for (index, chunk) in bytes.chunks(8).enumerate() {
            if index >= words {
                break;
            }
            let mut buf = [0u8; 8];
            buf[..chunk.len()].copy_from_slice(chunk);
            bitmap.words[index] = u64::from_le_bytes(buf);
        }
        if !cluster_count.is_multiple_of(64) {
            let keep = cluster_count % 64;
            let mask = (1u64 << keep) - 1;
            if let Some(last) = bitmap.words.last_mut() {
                *last &= mask;
            }
        }
        bitmap
    }

    pub fn set_used(&mut self, lcn: u64, clusters: u64) {
        let end = lcn.saturating_add(clusters).min(self.cluster_count);
        let mut cursor = lcn;
        while cursor < end {
            let word = (cursor / 64) as usize;
            let bit = cursor % 64;
            let room = (64 - bit).min(end - cursor);
            if let Some(slot) = self.words.get_mut(word) {
                let mask = if room == 64 {
                    u64::MAX
                } else {
                    ((1u64 << room) - 1) << bit
                };
                *slot |= mask;
            }
            cursor += room;
        }
    }

    pub fn is_used(&self, lcn: u64) -> bool {
        if lcn >= self.cluster_count {
            return false;
        }
        let word = self.words.get((lcn / 64) as usize).copied().unwrap_or(0);
        word & (1u64 << (lcn % 64)) != 0
    }

    pub fn first_free_run(&self, need: u64) -> Option<u64> {
        self.find_free_run(need).map(|(start, _)| start)
    }

    pub fn largest_free_run(&self) -> u64 {
        self.scan_free_runs().map(|(_, len)| len).max().unwrap_or(0)
    }

    fn find_free_run(&self, need: u64) -> Option<(u64, u64)> {
        if need == 0 {
            return Some((0, 0));
        }
        self.scan_free_runs().find(|(_, len)| *len >= need)
    }

    fn scan_free_runs(&self) -> FreeRunIter<'_> {
        FreeRunIter {
            bitmap: self,
            index: 0,
        }
    }
}

struct FreeRunIter<'a> {
    bitmap: &'a ClusterBitmap,
    index: u64,
}

impl Iterator for FreeRunIter<'_> {
    type Item = (u64, u64);

    fn next(&mut self) -> Option<Self::Item> {
        while self.index < self.bitmap.cluster_count && self.bitmap.is_used(self.index) {
            self.index += self.skip_used(self.index);
        }
        if self.index >= self.bitmap.cluster_count {
            return None;
        }
        let start = self.index;
        while self.index < self.bitmap.cluster_count && !self.bitmap.is_used(self.index) {
            self.index += self.skip_free(self.index);
        }
        Some((start, self.index - start))
    }
}

impl FreeRunIter<'_> {
    fn skip_used(&self, index: u64) -> u64 {
        self.skip_while(index, true)
    }

    fn skip_free(&self, index: u64) -> u64 {
        self.skip_while(index, false)
    }

    fn skip_while(&self, index: u64, used: bool) -> u64 {
        if !index.is_multiple_of(64) {
            return 1;
        }
        let word = self
            .bitmap
            .words
            .get((index / 64) as usize)
            .copied()
            .unwrap_or(0);
        let full = if used { u64::MAX } else { 0 };
        if word == full {
            (64u64).min(self.bitmap.cluster_count - index)
        } else {
            1
        }
    }
}

/// One `FSCTL_MOVE_FILE` step. `starting_vcn` stays stable across later moves
/// of the same bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedMove {
    pub file_id: u64,
    pub starting_vcn: u64,
    pub cluster_count: u64,
    pub dest_lcn: u64,
}

/// Result of searching for a contiguous run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClearPlan {
    Ready {
        target_lcn: u64,
        moves: Vec<PlannedMove>,
    },
    UnableToClear {
        largest_free_clusters: u64,
        needed_clusters: u64,
        reason: String,
    },
}

/// Where every file landed after replaying a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementCheck {
    pub largest_free_clusters: u64,
    pub first_adequate_lcn: Option<u64>,
    pub files: Vec<CheckedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedFile {
    pub id: u64,
    pub fragments: u32,
    pub clusters: u64,
    pub runs: Vec<(u64, u64)>,
}

/// Replay `moves` and report the layout. An error means a destination was not
/// free, a file was not movable, or bytes were lost.
pub fn check_placement(
    bitmap: &ClusterBitmap,
    files: &[VolumeFile],
    moves: &[PlannedMove],
    needed_clusters: u64,
) -> Result<PlacementCheck, String> {
    let mut sim = Sim::new(bitmap, files);
    for step in moves {
        sim.apply_move(step)?;
    }
    for file in files {
        let Some(current) = sim.files.iter().find(|item| item.id == file.id) else {
            return Err(format!("file {} disappeared during replay", file.id));
        };
        if current.total() != file.cluster_count() {
            return Err(format!("file {} changed size during replay", file.name));
        }
        let moved = moves.iter().any(|step| step.file_id == file.id);
        if !moved && !same_extents(&file.extents, &current.extents) {
            return Err(format!(
                "file {} was modified without a planned move",
                file.name
            ));
        }
    }
    let largest = sim.largest_free();
    let first_adequate_lcn = sim.first_free(needed_clusters);
    let files = sim
        .files
        .iter()
        .map(|file| CheckedFile {
            id: file.id,
            fragments: file.fragment_count(),
            clusters: file.total(),
            runs: file.merged_runs(),
        })
        .collect();
    Ok(PlacementCheck {
        largest_free_clusters: largest,
        first_adequate_lcn,
        files,
    })
}

/// Free `needed_clusters` contiguous clusters, moving as few bytes as possible.
///
/// When a free run already exists the result is [`ClearPlan::Ready`] with an
/// empty move list. Otherwise the cheapest window that can be cleared without
/// leaving a moved image fragmented is returned.
pub fn plan_contiguous_space(
    bitmap: &ClusterBitmap,
    cluster_size: u64,
    needed_clusters: u64,
    files: &[VolumeFile],
) -> ClearPlan {
    plan(bitmap, cluster_size, needed_clusters, files, None)
}

/// Make `target_id` one extent. Other moved images must also finish as one
/// extent. Non-image files may be split to free that run.
pub fn plan_defragment(
    bitmap: &ClusterBitmap,
    cluster_size: u64,
    files: &[VolumeFile],
    target_id: u64,
) -> ClearPlan {
    let Some(target) = files.iter().find(|file| file.id == target_id) else {
        return unable(0, 0, "The file to defragment is not on the volume.");
    };
    let needed = target.cluster_count();
    if needed == 0 {
        return unable(
            bitmap.largest_free_run(),
            0,
            "The file has no allocated clusters to move.",
        );
    }
    if !target.movable {
        return unable(
            bitmap.largest_free_run(),
            needed,
            "The file is unmovable, so it cannot be defragmented in place.",
        );
    }
    plan(bitmap, cluster_size, needed, files, Some(target_id))
}

fn plan(
    bitmap: &ClusterBitmap,
    cluster_size: u64,
    needed_clusters: u64,
    files: &[VolumeFile],
    anchor_id: Option<u64>,
) -> ClearPlan {
    if cluster_size == 0 {
        return unable(
            bitmap.largest_free_run(),
            needed_clusters,
            "Cluster size is unknown, so contiguous space cannot be planned.",
        );
    }
    if needed_clusters == 0 {
        return ClearPlan::Ready {
            target_lcn: 0,
            moves: Vec::new(),
        };
    }
    let largest = bitmap.largest_free_run();
    if needed_clusters > bitmap.cluster_count() {
        return unable(
            largest,
            needed_clusters,
            format!(
                "The volume has {} clusters, which is shorter than the {} required.",
                bitmap.cluster_count(),
                amount(needed_clusters, cluster_size)
            ),
        );
    }
    let prepared = prepare_files(files);
    if let Some(anchor_id) = anchor_id {
        if !prepared.iter().any(|file| {
            file.id == anchor_id && file.movable && file.cluster_count() == needed_clusters
        }) {
            return unable(
                largest,
                needed_clusters,
                "The file to defragment cannot be moved without splitting an allocated hole.",
            );
        }
    }

    if let Some(lcn) = bitmap.first_free_run(needed_clusters) {
        if let Some(anchor_id) = anchor_id {
            if let Some(moves) = direct_anchor(bitmap, &prepared, anchor_id, lcn) {
                return ClearPlan::Ready {
                    target_lcn: lcn,
                    moves,
                };
            }
        } else {
            return ClearPlan::Ready {
                target_lcn: lcn,
                moves: Vec::new(),
            };
        }
    }

    let blocked = blocked_ranges(bitmap, &prepared);
    let edges = boundary_edges(bitmap, &prepared);
    let mut candidates = Vec::new();
    for (gap_start, gap_len) in gaps(&blocked, bitmap.cluster_count()) {
        if gap_len < needed_clusters {
            continue;
        }
        for start in window_starts(gap_start, gap_len, needed_clusters, &edges) {
            let (bytes, count) =
                lower_bound(&prepared, start, needed_clusters, anchor_id, cluster_size);
            candidates.push((bytes, count, start));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    candidates.dedup();

    let mut best: Option<Scored> = None;
    let mut saw_window = false;
    let mut saw_image = false;
    let mut saw_space = false;
    for (bound_bytes, bound_files, start) in candidates {
        if let Some(best) = &best {
            if bound_bytes > best.bytes {
                break;
            }
            if bound_bytes == best.bytes && bound_files > best.files {
                continue;
            }
        }
        saw_window = true;
        let mut window_image = false;
        let mut window_ok = None;
        for images_first in [true, false] {
            match plan_window(
                bitmap,
                &prepared,
                start,
                needed_clusters,
                anchor_id,
                images_first,
            ) {
                Ok(moves) => {
                    window_ok = Some(moves);
                    break;
                }
                Err(WindowFail::Image) => window_image = true,
                Err(WindowFail::Space) | Err(WindowFail::Blocked) => {}
            }
        }
        if window_image {
            saw_image = true;
        } else if window_ok.is_none() {
            saw_space = true;
        }
        let Some(moves) = window_ok else {
            continue;
        };
        let Ok(check) = check_placement(bitmap, &prepared, &moves, needed_clusters) else {
            saw_space = true;
            continue;
        };
        if !moved_images_intact(&prepared, &moves, &check) {
            saw_image = true;
            continue;
        }
        let target_lcn = if let Some(anchor_id) = anchor_id {
            let Some(file) = check.files.iter().find(|file| file.id == anchor_id) else {
                continue;
            };
            if file.fragments != 1 || file.runs.len() != 1 || file.runs[0].1 != needed_clusters {
                saw_image = true;
                continue;
            }
            file.runs[0].0
        } else if let Some(lcn) = check.first_adequate_lcn {
            lcn
        } else {
            saw_space = true;
            continue;
        };
        let (bytes, count) = plan_cost(&moves, &prepared, cluster_size);
        let scored = Scored {
            bytes,
            files: count,
            target_lcn,
            moves,
        };
        let replace = match &best {
            None => true,
            Some(current) => {
                (
                    scored.bytes,
                    scored.files,
                    scored.target_lcn,
                    scored.moves.len(),
                ) < (
                    current.bytes,
                    current.files,
                    current.target_lcn,
                    current.moves.len(),
                )
            }
        };
        if replace {
            best = Some(scored);
        }
    }

    if let Some(best) = best {
        return ClearPlan::Ready {
            target_lcn: best.target_lcn,
            moves: best.moves,
        };
    }
    unable(
        largest,
        needed_clusters,
        failure_reason(
            saw_window,
            saw_image,
            saw_space,
            largest,
            needed_clusters,
            cluster_size,
        ),
    )
}

struct Scored {
    bytes: u64,
    files: usize,
    target_lcn: u64,
    moves: Vec<PlannedMove>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowFail {
    Image,
    Space,
    Blocked,
}

fn failure_reason(
    saw_window: bool,
    saw_image: bool,
    saw_space: bool,
    largest: u64,
    needed: u64,
    cluster_size: u64,
) -> String {
    if !saw_window {
        format!(
            "Every range of {} clusters overlaps an unmovable or system file. Largest contiguous free run is {}.",
            amount(needed, cluster_size),
            amount(largest, cluster_size)
        )
    } else if saw_image {
        format!(
            "No contiguous destination can hold an image file without splitting it. Largest contiguous free run is {}; {} are required.",
            amount(largest, cluster_size),
            amount(needed, cluster_size)
        )
    } else if saw_space {
        format!(
            "Not enough free space can be gathered into one run. Largest contiguous free run is {}; {} are required.",
            amount(largest, cluster_size),
            amount(needed, cluster_size)
        )
    } else {
        format!(
            "Contiguous space could not be cleared. Largest contiguous free run is {}; {} are required.",
            amount(largest, cluster_size),
            amount(needed, cluster_size)
        )
    }
}

fn unable(largest: u64, needed: u64, reason: impl Into<String>) -> ClearPlan {
    ClearPlan::UnableToClear {
        largest_free_clusters: largest,
        needed_clusters: needed,
        reason: reason.into(),
    }
}

fn amount(clusters: u64, cluster_size: u64) -> String {
    format!(
        "{clusters} clusters ({} bytes)",
        format_bytes(clusters.saturating_mul(cluster_size))
    )
}

fn direct_anchor(
    bitmap: &ClusterBitmap,
    files: &[VolumeFile],
    anchor_id: u64,
    dest: u64,
) -> Option<Vec<PlannedMove>> {
    let mut sim = Sim::new(bitmap, files);
    let index = sim.index_of(anchor_id)?;
    if !sim.relocate_contiguous(index, dest) {
        return None;
    }
    if sim.fragment_count(index) != 1 {
        return None;
    }
    let moves = sim.moves.clone();
    let needed = sim.total(index);
    let check = check_placement(bitmap, files, &moves, needed).ok()?;
    if !moved_images_intact(files, &moves, &check) {
        return None;
    }
    Some(moves)
}

fn moved_images_intact(
    files: &[VolumeFile],
    moves: &[PlannedMove],
    check: &PlacementCheck,
) -> bool {
    let moved: BTreeSet<u64> = moves.iter().map(|step| step.file_id).collect();
    files
        .iter()
        .filter(|file| file.is_image && moved.contains(&file.id))
        .all(|file| {
            check
                .files
                .iter()
                .find(|item| item.id == file.id)
                .is_some_and(|item| item.fragments == 1 && item.clusters == file.cluster_count())
        })
}

fn plan_cost(moves: &[PlannedMove], files: &[VolumeFile], cluster_size: u64) -> (u64, usize) {
    let mut ids = BTreeSet::new();
    for step in moves {
        ids.insert(step.file_id);
    }
    let clusters = ids
        .iter()
        .filter_map(|id| files.iter().find(|file| file.id == *id))
        .map(VolumeFile::cluster_count)
        .sum::<u64>();
    (clusters.saturating_mul(cluster_size), ids.len())
}

fn lower_bound(
    files: &[VolumeFile],
    start: u64,
    needed: u64,
    anchor_id: Option<u64>,
    cluster_size: u64,
) -> (u64, usize) {
    let end = start + needed;
    let mut ids = BTreeSet::new();
    let mut clusters = 0u64;
    for file in files {
        if !file.movable || !file_overlaps(file, start, end) {
            continue;
        }
        if ids.insert(file.id) {
            clusters += file.cluster_count();
        }
    }
    if let Some(anchor_id) = anchor_id {
        if let Some(anchor) = files.iter().find(|file| file.id == anchor_id) {
            if ids.insert(anchor.id) {
                clusters += anchor.cluster_count();
            }
        }
    }
    (clusters.saturating_mul(cluster_size), ids.len())
}

fn plan_window(
    bitmap: &ClusterBitmap,
    files: &[VolumeFile],
    start: u64,
    needed: u64,
    anchor_id: Option<u64>,
    images_first: bool,
) -> Result<Vec<PlannedMove>, WindowFail> {
    let mut sim = Sim::new(bitmap, files);
    if ranges_overlap_any(&sim.blocked_fixed, start, needed) {
        return Err(WindowFail::Blocked);
    }
    let anchor = anchor_id.and_then(|id| sim.index_of(id));
    if anchor_id.is_some() && anchor.is_none() {
        return Err(WindowFail::Space);
    }
    sim.reserve(start, needed);
    let (images, nons) = sim.blockers(start, needed, anchor);
    let order_images_first = images_first;
    let step_images = |sim: &mut Sim| -> Result<(), WindowFail> {
        for index in &images {
            if !sim.relocate_image(*index) {
                return Err(WindowFail::Image);
            }
            if sim.overlaps(*index, start, needed) || sim.fragment_count(*index) != 1 {
                return Err(WindowFail::Image);
            }
        }
        Ok(())
    };
    let step_nons = |sim: &mut Sim| -> Result<(), WindowFail> {
        for index in &nons {
            if !sim.overlaps(*index, start, needed) {
                continue;
            }
            if !sim.relocate_flexible(*index) || sim.overlaps(*index, start, needed) {
                return Err(WindowFail::Space);
            }
        }
        Ok(())
    };
    if order_images_first {
        step_images(&mut sim)?;
        step_nons(&mut sim)?;
    } else {
        step_nons(&mut sim)?;
        step_images(&mut sim)?;
    }
    if let Some(anchor) = anchor {
        let image = sim.files[anchor].is_image;
        if !sim.place_anchor(anchor, start, needed) {
            return Err(if image {
                WindowFail::Image
            } else {
                WindowFail::Space
            });
        }
    } else if sim.occupied(start, needed) {
        return Err(WindowFail::Space);
    }
    Ok(sim.moves)
}

fn prepare_files(files: &[VolumeFile]) -> Vec<VolumeFile> {
    let mut files = files.to_vec();
    mark_overlaps(&mut files);
    for file in &mut files {
        if file.is_image && !vcn_contiguous(file) {
            file.movable = false;
        }
        file.extents.retain(|extent| extent.clusters > 0);
        file.extents.sort_by_key(|extent| extent.vcn);
    }
    files
}

fn mark_overlaps(files: &mut [VolumeFile]) {
    let mut events = Vec::new();
    for (index, file) in files.iter().enumerate() {
        if !file.movable {
            continue;
        }
        for extent in &file.extents {
            if extent.clusters == 0 {
                continue;
            }
            events.push((extent.lcn, false, index));
            events.push((extent.lcn + extent.clusters, true, index));
        }
    }
    events.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut active = BTreeSet::new();
    let mut bad = BTreeSet::new();
    for (_, is_end, index) in events {
        if is_end {
            active.remove(&index);
        } else {
            if !active.is_empty() {
                bad.insert(index);
                bad.extend(active.iter().copied());
            }
            active.insert(index);
        }
    }
    for index in bad {
        files[index].movable = false;
    }
}

fn vcn_contiguous(file: &VolumeFile) -> bool {
    let mut extents: Vec<&FileExtent> = file.extents.iter().filter(|e| e.clusters > 0).collect();
    if extents.is_empty() {
        return false;
    }
    extents.sort_by_key(|extent| extent.vcn);
    let mut next = extents[0].vcn;
    for extent in extents {
        if extent.vcn != next {
            return false;
        }
        next += extent.clusters;
    }
    true
}

fn blocked_ranges(bitmap: &ClusterBitmap, files: &[VolumeFile]) -> Vec<(u64, u64)> {
    let used = bitmap.scan_free_runs_complement();
    let movable = files
        .iter()
        .filter(|file| file.movable)
        .flat_map(|file| {
            file.extents
                .iter()
                .map(|extent| (extent.lcn, extent.clusters))
        })
        .collect::<Vec<_>>();
    subtract_merged(&merge_ranges(used), &merge_ranges(movable))
}

fn boundary_edges(bitmap: &ClusterBitmap, files: &[VolumeFile]) -> Vec<u64> {
    let mut edges = Vec::new();
    for (start, len) in bitmap.scan_free_runs() {
        edges.push(start);
        edges.push(start + len);
    }
    for file in files {
        for extent in &file.extents {
            edges.push(extent.lcn);
            edges.push(extent.lcn + extent.clusters);
        }
    }
    edges.sort_unstable();
    edges.dedup();
    edges
}

fn window_starts(gap_start: u64, gap_len: u64, needed: u64, edges: &[u64]) -> Vec<u64> {
    let count = gap_len - needed + 1;
    if count <= 512 {
        return (0..count).map(|offset| gap_start + offset).collect();
    }
    let last = gap_start + gap_len - needed;
    let mut starts = vec![gap_start, last];
    for &edge in edges {
        if (gap_start..=last).contains(&edge) {
            starts.push(edge);
        }
        if edge >= needed {
            let aligned = edge - needed;
            if (gap_start..=last).contains(&aligned) {
                starts.push(aligned);
            }
        }
    }
    starts.sort_unstable();
    starts.dedup();
    starts
}

fn gaps(blocked: &[(u64, u64)], cluster_count: u64) -> Vec<(u64, u64)> {
    let blocked = merge_ranges(blocked.to_vec());
    let mut out = Vec::new();
    let mut cursor = 0u64;
    for (start, len) in blocked {
        if start > cursor {
            out.push((cursor, start - cursor));
        }
        cursor = cursor.max(start + len);
    }
    if cursor < cluster_count {
        out.push((cursor, cluster_count - cursor));
    }
    out
}

fn file_overlaps(file: &VolumeFile, start: u64, end: u64) -> bool {
    file.extents.iter().any(|extent| {
        extent.clusters > 0 && extent.lcn < end && start < extent.lcn + extent.clusters
    })
}

fn same_extents(left: &[FileExtent], right: &[SimExtent]) -> bool {
    let mut left: Vec<(u64, u64, u64)> = left
        .iter()
        .filter(|extent| extent.clusters > 0)
        .map(|extent| (extent.vcn, extent.lcn, extent.clusters))
        .collect();
    let mut right: Vec<(u64, u64, u64)> = right
        .iter()
        .filter(|extent| extent.clusters > 0)
        .map(|extent| (extent.vcn, extent.lcn, extent.clusters))
        .collect();
    left.sort();
    right.sort();
    left == right
}

#[derive(Clone, Debug)]
struct SimFile {
    id: u64,
    is_image: bool,
    movable: bool,
    extents: Vec<SimExtent>,
}

#[derive(Clone, Debug)]
struct SimExtent {
    vcn: u64,
    lcn: u64,
    clusters: u64,
}

impl SimFile {
    fn total(&self) -> u64 {
        self.extents.iter().map(|extent| extent.clusters).sum()
    }

    fn fragment_count(&self) -> u32 {
        fragment_count(&self.extents)
    }

    fn merged_runs(&self) -> Vec<(u64, u64)> {
        merged_runs(&self.extents)
    }
}

#[derive(Clone, Debug)]
struct Sim {
    cluster_count: u64,
    free: BTreeMap<u64, u64>,
    reserved: BTreeMap<u64, u64>,
    blocked_fixed: Vec<(u64, u64)>,
    files: Vec<SimFile>,
    moves: Vec<PlannedMove>,
}

impl Sim {
    fn new(bitmap: &ClusterBitmap, files: &[VolumeFile]) -> Self {
        let mut free = BTreeMap::new();
        for (start, len) in bitmap.scan_free_runs() {
            map_insert(&mut free, start, len);
        }
        let files = files
            .iter()
            .map(|file| {
                let mut extents: Vec<SimExtent> = file
                    .extents
                    .iter()
                    .filter(|extent| extent.clusters > 0)
                    .map(|extent| SimExtent {
                        vcn: extent.vcn,
                        lcn: extent.lcn,
                        clusters: extent.clusters,
                    })
                    .collect();
                extents.sort_by_key(|extent| extent.vcn);
                for extent in &extents {
                    map_take_overlap(&mut free, extent.lcn, extent.clusters);
                }
                SimFile {
                    id: file.id,
                    is_image: file.is_image,
                    movable: file.movable,
                    extents,
                }
            })
            .collect::<Vec<_>>();
        let blocked_fixed = blocked_ranges(bitmap, &files_as_volume(&files));
        Self {
            cluster_count: bitmap.cluster_count(),
            free,
            reserved: BTreeMap::new(),
            blocked_fixed,
            files,
            moves: Vec::new(),
        }
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.files.iter().position(|file| file.id == id)
    }

    fn total(&self, index: usize) -> u64 {
        self.files[index].total()
    }

    fn fragment_count(&self, index: usize) -> u32 {
        self.files[index].fragment_count()
    }

    fn reserve(&mut self, start: u64, len: u64) {
        map_take_overlap(&mut self.free, start, len);
        map_insert(&mut self.reserved, start, len);
    }

    fn unreserve(&mut self, start: u64, len: u64) {
        map_take_overlap(&mut self.reserved, start, len);
    }

    fn blockers(&self, start: u64, needed: u64, anchor: Option<usize>) -> (Vec<usize>, Vec<usize>) {
        let mut images = Vec::new();
        let mut nons = Vec::new();
        for (index, _) in self.files.iter().enumerate() {
            if Some(index) == anchor || !self.files[index].movable {
                continue;
            }
            if !self.overlaps(index, start, needed) {
                continue;
            }
            if self.files[index].is_image {
                images.push(index);
            } else {
                nons.push(index);
            }
        }
        images.sort_by_key(|&index| std::cmp::Reverse(self.total(index)));
        nons.sort_by_key(|&index| std::cmp::Reverse(self.total(index)));
        (images, nons)
    }

    fn overlaps(&self, index: usize, start: u64, len: u64) -> bool {
        let end = start + len;
        self.files[index]
            .extents
            .iter()
            .any(|extent| extent.lcn < end && start < extent.lcn + extent.clusters)
    }

    fn occupied(&self, start: u64, len: u64) -> bool {
        self.files.iter().any(|file| {
            file.extents
                .iter()
                .any(|extent| ranges_overlap(extent.lcn, extent.clusters, start, len))
        })
    }

    fn relocate_image(&mut self, index: usize) -> bool {
        let total = self.total(index);
        if total == 0 {
            return false;
        }
        if let Some(dest) = self.best_fit(total) {
            if self.relocate_contiguous(index, dest) {
                return true;
            }
        }
        self.relocate_via_spans(index)
    }

    fn relocate_flexible(&mut self, index: usize) -> bool {
        let total = self.total(index);
        if total == 0 {
            return true;
        }
        if let Some(dest) = self.best_fit(total) {
            if self.relocate_contiguous(index, dest) {
                return true;
            }
        }
        let Some(parts) = self.peek_scattered(total) else {
            return false;
        };
        self.relocate_onto_parts(index, &parts)
    }

    fn relocate_via_spans(&mut self, index: usize) -> bool {
        let total = self.total(index);
        let mut ranked = Vec::new();
        for start in self.span_starts(index, total) {
            if !self.span_clearable(index, start, total) {
                continue;
            }
            ranked.push((self.foreign_clusters(index, start, total), start));
        }
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        for (_, start) in ranked.into_iter().take(48) {
            let mut trial = self.clone();
            if trial.place_on_span(index, start, total) {
                *self = trial;
                return true;
            }
        }
        false
    }

    fn place_on_span(&mut self, index: usize, span_start: u64, total: u64) -> bool {
        if !self.span_clearable(index, span_start, total) {
            return false;
        }
        let overlaps_self = self.overlaps(index, span_start, total);
        let foreign = self.foreign_clusters(index, span_start, total);
        let free_out = self
            .free_total()
            .saturating_sub(self.free_inside(span_start, total));
        if overlaps_self {
            let released = self.clusters_released_outside(index, span_start, total);
            if free_out < total || free_out - total + released < foreign {
                return false;
            }
        } else if free_out < foreign {
            return false;
        }
        self.reserve(span_start, total);
        if overlaps_self {
            let Some(parts) = self.peek_scattered(total) else {
                return false;
            };
            if !self.relocate_onto_parts(index, &parts) {
                return false;
            }
        }
        if !self.evict_foreign(index, span_start, total) {
            return false;
        }
        if self.occupied(span_start, total) {
            return false;
        }
        self.unreserve(span_start, total);
        self.release_unoccupied(span_start, total);
        self.relocate_contiguous(index, span_start) && self.fragment_count(index) == 1
    }

    fn place_anchor(&mut self, index: usize, window: u64, needed: u64) -> bool {
        if self.total(index) != needed {
            return false;
        }
        if self.overlaps(index, window, needed) {
            let Some(parts) = self.peek_scattered(needed) else {
                return false;
            };
            if !self.relocate_onto_parts(index, &parts) {
                return false;
            }
        }
        if self.occupied(window, needed) || self.overlaps(index, window, needed) {
            return false;
        }
        self.unreserve(window, needed);
        self.release_unoccupied(window, needed);
        self.relocate_contiguous(index, window) && self.fragment_count(index) == 1
    }

    fn evict_foreign(&mut self, self_index: usize, span_start: u64, span_len: u64) -> bool {
        loop {
            let Some((index, vcn, len)) = self.foreign_slice(self_index, span_start, span_len)
            else {
                return true;
            };
            if self.files[index].is_image || !self.files[index].movable {
                return false;
            }
            let Some(parts) = self.peek_scattered(len) else {
                return false;
            };
            if !self.move_slice(index, vcn, &parts) {
                return false;
            }
        }
    }

    fn foreign_slice(
        &self,
        self_index: usize,
        span_start: u64,
        span_len: u64,
    ) -> Option<(usize, u64, u64)> {
        let end = span_start + span_len;
        for (index, file) in self.files.iter().enumerate() {
            if index == self_index {
                continue;
            }
            for extent in &file.extents {
                let lo = extent.lcn.max(span_start);
                let hi = (extent.lcn + extent.clusters).min(end);
                if hi > lo {
                    let offset = lo - extent.lcn;
                    return Some((index, extent.vcn + offset, hi - lo));
                }
            }
        }
        None
    }

    fn relocate_contiguous(&mut self, index: usize, dest: u64) -> bool {
        let total = self.total(index);
        if total == 0 || !self.range_free(dest, total) || self.overlaps(index, dest, total) {
            return false;
        }
        let extents = self.files[index].extents.clone();
        let mut cursor = dest;
        for extent in extents {
            let step = PlannedMove {
                file_id: self.files[index].id,
                starting_vcn: extent.vcn,
                cluster_count: extent.clusters,
                dest_lcn: cursor,
            };
            if self.apply_move(&step).is_err() {
                return false;
            }
            cursor += extent.clusters;
        }
        true
    }

    fn relocate_onto_parts(&mut self, index: usize, parts: &[(u64, u64)]) -> bool {
        let total = self.total(index);
        if parts.iter().map(|part| part.1).sum::<u64>() != total {
            return false;
        }
        let extents = self.files[index].extents.clone();
        let mut ext_i = 0usize;
        let mut ext_off = 0u64;
        for &(dest, dest_len) in parts {
            let mut left = dest_len;
            let mut dest_cursor = dest;
            while left > 0 {
                if ext_i >= extents.len() {
                    return false;
                }
                let extent = &extents[ext_i];
                let avail = extent.clusters - ext_off;
                let count = avail.min(left);
                let step = PlannedMove {
                    file_id: self.files[index].id,
                    starting_vcn: extent.vcn + ext_off,
                    cluster_count: count,
                    dest_lcn: dest_cursor,
                };
                if self.apply_move(&step).is_err() {
                    return false;
                }
                dest_cursor += count;
                left -= count;
                ext_off += count;
                if ext_off == extent.clusters {
                    ext_i += 1;
                    ext_off = 0;
                }
            }
        }
        true
    }

    fn move_slice(&mut self, index: usize, vcn: u64, parts: &[(u64, u64)]) -> bool {
        let mut cursor = vcn;
        for &(dest, len) in parts {
            let step = PlannedMove {
                file_id: self.files[index].id,
                starting_vcn: cursor,
                cluster_count: len,
                dest_lcn: dest,
            };
            if self.apply_move(&step).is_err() {
                return false;
            }
            cursor += len;
        }
        true
    }

    fn apply_move(&mut self, step: &PlannedMove) -> Result<(), String> {
        let Some(index) = self.index_of(step.file_id) else {
            return Err(format!("missing file {}", step.file_id));
        };
        if !self.files[index].movable {
            return Err(format!("file {} is unmovable", step.file_id));
        }
        if step.cluster_count == 0 {
            return Ok(());
        }
        if !self.range_free(step.dest_lcn, step.cluster_count) {
            return Err(format!(
                "destination {} is not free for {} clusters",
                step.dest_lcn, step.cluster_count
            ));
        }
        let Some(sources) = self.sources_for(index, step.starting_vcn, step.cluster_count) else {
            return Err(format!(
                "file {} has no VCN {} length {}",
                step.file_id, step.starting_vcn, step.cluster_count
            ));
        };
        for &(src, len) in &sources {
            if ranges_overlap(src, len, step.dest_lcn, step.cluster_count) {
                return Err("destination overlaps the source extent".to_string());
            }
        }
        if !map_allocate(&mut self.free, step.dest_lcn, step.cluster_count) {
            return Err("could not allocate the destination".to_string());
        }
        for (src, len) in sources {
            self.release(src, len);
        }
        self.rewrite(index, step.starting_vcn, step.cluster_count, step.dest_lcn);
        self.moves.push(step.clone());
        Ok(())
    }

    fn sources_for(&self, index: usize, vcn: u64, count: u64) -> Option<Vec<(u64, u64)>> {
        let end = vcn + count;
        let mut cursor = vcn;
        let mut out = Vec::new();
        let mut extents = self.files[index].extents.clone();
        extents.sort_by_key(|extent| extent.vcn);
        for extent in extents {
            if extent.vcn + extent.clusters <= cursor {
                continue;
            }
            if extent.vcn > cursor || extent.vcn >= end {
                break;
            }
            let take_end = end.min(extent.vcn + extent.clusters);
            let offset = cursor - extent.vcn;
            let len = take_end - cursor;
            out.push((extent.lcn + offset, len));
            cursor = take_end;
            if cursor == end {
                return Some(out);
            }
        }
        None
    }

    fn rewrite(&mut self, index: usize, vcn: u64, count: u64, dest: u64) {
        let end = vcn + count;
        let mut kept = Vec::new();
        for extent in std::mem::take(&mut self.files[index].extents) {
            let ext_end = extent.vcn + extent.clusters;
            if ext_end <= vcn || extent.vcn >= end {
                kept.push(extent);
                continue;
            }
            if extent.vcn < vcn {
                kept.push(SimExtent {
                    vcn: extent.vcn,
                    lcn: extent.lcn,
                    clusters: vcn - extent.vcn,
                });
            }
            if ext_end > end {
                let offset = end - extent.vcn;
                kept.push(SimExtent {
                    vcn: end,
                    lcn: extent.lcn + offset,
                    clusters: ext_end - end,
                });
            }
        }
        kept.push(SimExtent {
            vcn,
            lcn: dest,
            clusters: count,
        });
        kept.sort_by_key(|extent| extent.vcn);
        self.files[index].extents = merge_extents(kept);
    }

    fn release(&mut self, start: u64, len: u64) {
        for (part, part_len) in subtract_map(start, len, &self.reserved) {
            map_insert(&mut self.free, part, part_len);
        }
    }

    fn release_unoccupied(&mut self, start: u64, len: u64) {
        let mut cuts = vec![start, start + len];
        for file in &self.files {
            for extent in &file.extents {
                let lo = extent.lcn.max(start);
                let hi = (extent.lcn + extent.clusters).min(start + len);
                if lo < hi {
                    cuts.push(lo);
                    cuts.push(hi);
                }
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        for pair in cuts.windows(2) {
            let (part, part_end) = (pair[0], pair[1]);
            if part < part_end && !self.occupied(part, part_end - part) {
                self.release(part, part_end - part);
            }
        }
    }

    fn span_starts(&self, index: usize, len: u64) -> Vec<u64> {
        let mut walls = self.blocked_fixed.clone();
        for (&start, &wall_len) in &self.reserved {
            walls.push((start, wall_len));
        }
        for (file_index, file) in self.files.iter().enumerate() {
            if file_index == index {
                continue;
            }
            if file.is_image || !file.movable {
                for extent in &file.extents {
                    walls.push((extent.lcn, extent.clusters));
                }
            }
        }
        let walls = merge_ranges(walls);
        let mut starts = vec![0];
        for (start, wall_len) in walls {
            let next = start + wall_len;
            if next < self.cluster_count {
                starts.push(next);
            }
        }
        starts.retain(|start| start.saturating_add(len) <= self.cluster_count);
        starts.sort_unstable();
        starts.dedup();
        starts
    }

    fn span_clearable(&self, index: usize, start: u64, len: u64) -> bool {
        if start.saturating_add(len) > self.cluster_count {
            return false;
        }
        if map_overlaps(&self.reserved, start, len)
            || ranges_overlap_any(&self.blocked_fixed, start, len)
        {
            return false;
        }
        let end = start + len;
        for (file_index, file) in self.files.iter().enumerate() {
            if file_index == index {
                continue;
            }
            for extent in &file.extents {
                if extent.lcn < end
                    && start < extent.lcn + extent.clusters
                    && (file.is_image || !file.movable)
                {
                    return false;
                }
            }
        }
        true
    }

    fn foreign_clusters(&self, index: usize, start: u64, len: u64) -> u64 {
        let end = start + len;
        let mut total = 0u64;
        for (file_index, file) in self.files.iter().enumerate() {
            if file_index == index {
                continue;
            }
            for extent in &file.extents {
                let lo = extent.lcn.max(start);
                let hi = (extent.lcn + extent.clusters).min(end);
                if hi > lo {
                    total += hi - lo;
                }
            }
        }
        total
    }

    fn clusters_released_outside(&self, index: usize, span_start: u64, span_len: u64) -> u64 {
        let mut total = 0u64;
        for extent in &self.files[index].extents {
            for (part, len) in subtract_map(extent.lcn, extent.clusters, &self.reserved) {
                let end = span_start + span_len;
                let lo = part.max(span_start);
                let hi = (part + len).min(end);
                let inside = hi.saturating_sub(lo);
                total += len.saturating_sub(inside);
            }
        }
        total
    }

    fn best_fit(&self, need: u64) -> Option<u64> {
        let mut best: Option<(u64, u64)> = None;
        for (&start, &len) in &self.free {
            if len < need {
                continue;
            }
            let better = best.is_none_or(|(best_len, best_start)| {
                len < best_len || (len == best_len && start < best_start)
            });
            if better {
                best = Some((len, start));
            }
        }
        best.map(|(_, start)| start)
    }

    fn peek_scattered(&self, need: u64) -> Option<Vec<(u64, u64)>> {
        if need == 0 {
            return Some(Vec::new());
        }
        if self.free_total() < need {
            return None;
        }
        let mut runs: Vec<(u64, u64)> = self
            .free
            .iter()
            .map(|(&start, &len)| (start, len))
            .collect();
        runs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut out = Vec::new();
        let mut left = need;
        for (start, len) in runs {
            if left == 0 {
                break;
            }
            let count = len.min(left);
            out.push((start, count));
            left -= count;
        }
        (left == 0).then_some(out)
    }

    fn range_free(&self, start: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let Some((&run_start, &run_len)) = self.free.range(..=start).next_back() else {
            return false;
        };
        start >= run_start && start + len <= run_start + run_len
    }

    fn free_total(&self) -> u64 {
        self.free.values().sum()
    }

    fn free_inside(&self, start: u64, len: u64) -> u64 {
        let end = start + len;
        self.free
            .iter()
            .map(|(&run_start, &run_len)| {
                let lo = run_start.max(start);
                let hi = (run_start + run_len).min(end);
                hi.saturating_sub(lo)
            })
            .sum()
    }

    fn largest_free(&self) -> u64 {
        self.free.values().copied().max().unwrap_or(0)
    }

    fn first_free(&self, need: u64) -> Option<u64> {
        if need == 0 {
            return Some(0);
        }
        self.free
            .iter()
            .find(|(_, len)| **len >= need)
            .map(|(&start, _)| start)
    }
}

fn files_as_volume(files: &[SimFile]) -> Vec<VolumeFile> {
    files
        .iter()
        .map(|file| VolumeFile {
            id: file.id,
            name: String::new(),
            extents: file
                .extents
                .iter()
                .map(|extent| FileExtent {
                    vcn: extent.vcn,
                    lcn: extent.lcn,
                    clusters: extent.clusters,
                })
                .collect(),
            movable: file.movable,
            is_image: file.is_image,
        })
        .collect()
}

fn fragment_count(extents: &[SimExtent]) -> u32 {
    let runs = merged_runs(extents);
    u32::try_from(runs.len()).unwrap_or(u32::MAX)
}

fn merged_runs(extents: &[SimExtent]) -> Vec<(u64, u64)> {
    let runs: Vec<(u64, u64)> = extents
        .iter()
        .filter(|extent| extent.clusters > 0)
        .map(|extent| (extent.lcn, extent.clusters))
        .collect();
    merge_ranges(runs)
}

fn merge_extents(extents: Vec<SimExtent>) -> Vec<SimExtent> {
    let mut out: Vec<SimExtent> = Vec::new();
    for extent in extents {
        if extent.clusters == 0 {
            continue;
        }
        if let Some(prev) = out.last_mut() {
            let adjacent =
                prev.vcn + prev.clusters == extent.vcn && prev.lcn + prev.clusters == extent.lcn;
            if adjacent {
                prev.clusters += extent.clusters;
                continue;
            }
        }
        out.push(extent);
    }
    out
}

fn merge_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.retain(|(_, len)| *len > 0);
    ranges.sort_by_key(|range| range.0);
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (start, len) in ranges {
        if let Some((prev_start, prev_len)) = out.last_mut() {
            if start <= *prev_start + *prev_len {
                let end = (start + len).max(*prev_start + *prev_len);
                *prev_len = end - *prev_start;
                continue;
            }
        }
        out.push((start, len));
    }
    out
}

fn subtract_merged(base: &[(u64, u64)], cut: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let base = merge_ranges(base.to_vec());
    let cut = merge_ranges(cut.to_vec());
    let mut out = Vec::new();
    let mut cut_index = 0usize;
    for (start, len) in base {
        let end = start + len;
        let mut cursor = start;
        while cut_index < cut.len() && cut[cut_index].0 + cut[cut_index].1 <= cursor {
            cut_index += 1;
        }
        let mut index = cut_index;
        while index < cut.len() && cut[index].0 < end {
            let (cut_start, cut_len) = cut[index];
            let cut_end = cut_start + cut_len;
            if cut_start > cursor {
                out.push((cursor, cut_start.min(end) - cursor));
            }
            cursor = cursor.max(cut_end);
            if cursor >= end {
                break;
            }
            index += 1;
        }
        if cursor < end {
            out.push((cursor, end - cursor));
        }
    }
    out
}

fn subtract_map(start: u64, len: u64, cut: &BTreeMap<u64, u64>) -> Vec<(u64, u64)> {
    let mut parts = vec![(start, len)];
    for (&cut_start, &cut_len) in cut {
        let mut next = Vec::new();
        for (part, part_len) in parts {
            next.extend(subtract_one(part, part_len, cut_start, cut_len));
        }
        parts = next;
    }
    parts.retain(|(_, part_len)| *part_len > 0);
    parts
}

fn subtract_one(start: u64, len: u64, cut_start: u64, cut_len: u64) -> Vec<(u64, u64)> {
    let end = start + len;
    let cut_end = cut_start + cut_len;
    if end <= cut_start || start >= cut_end || len == 0 {
        return vec![(start, len)];
    }
    let mut out = Vec::new();
    if start < cut_start {
        out.push((start, cut_start - start));
    }
    if end > cut_end {
        out.push((cut_end, end - cut_end));
    }
    out
}

fn map_insert(map: &mut BTreeMap<u64, u64>, start: u64, len: u64) {
    if len == 0 {
        return;
    }
    let mut start = start;
    let mut end = start + len;
    if let Some((&prev_start, &prev_len)) = map.range(..=start).next_back() {
        if prev_start + prev_len >= start {
            start = prev_start;
            end = end.max(prev_start + prev_len);
            map.remove(&prev_start);
        }
    }
    let overlapping: Vec<u64> = map.range(start..end).map(|(key, _)| *key).collect();
    for key in overlapping {
        let run_len = map.remove(&key).unwrap_or(0);
        end = end.max(key + run_len);
    }
    if let Some(next_len) = map.remove(&end) {
        end += next_len;
    }
    map.insert(start, end - start);
}

fn map_allocate(map: &mut BTreeMap<u64, u64>, start: u64, len: u64) -> bool {
    if len == 0 {
        return true;
    }
    let Some((&run_start, &run_len)) = map.range(..=start).next_back() else {
        return false;
    };
    if start < run_start || start + len > run_start + run_len {
        return false;
    }
    map.remove(&run_start);
    if start > run_start {
        map.insert(run_start, start - run_start);
    }
    let run_end = run_start + run_len;
    let alloc_end = start + len;
    if alloc_end < run_end {
        map.insert(alloc_end, run_end - alloc_end);
    }
    true
}

fn map_take_overlap(map: &mut BTreeMap<u64, u64>, start: u64, len: u64) {
    if len == 0 {
        return;
    }
    let end = start + len;
    let keys: Vec<u64> = map
        .range(..end)
        .map(|(key, _)| *key)
        .filter(|key| {
            let run_len = map[key];
            *key + run_len > start
        })
        .collect();
    for key in keys {
        let Some(run_len) = map.remove(&key) else {
            continue;
        };
        let run_end = key + run_len;
        if key < start {
            map.insert(key, start - key);
        }
        if run_end > end {
            map.insert(end, run_end - end);
        }
    }
}

fn map_overlaps(map: &BTreeMap<u64, u64>, start: u64, len: u64) -> bool {
    let end = start + len;
    map.iter()
        .any(|(&run_start, &run_len)| run_start < end && start < run_start + run_len)
}

fn ranges_overlap(a_start: u64, a_len: u64, b_start: u64, b_len: u64) -> bool {
    a_start < b_start + b_len && b_start < a_start + a_len
}

fn ranges_overlap_any(ranges: &[(u64, u64)], start: u64, len: u64) -> bool {
    ranges
        .iter()
        .any(|(range_start, range_len)| ranges_overlap(*range_start, *range_len, start, len))
}

impl ClusterBitmap {
    fn scan_free_runs_complement(&self) -> Vec<(u64, u64)> {
        let mut used = Vec::new();
        let mut index = 0u64;
        while index < self.cluster_count {
            if !self.is_used(index) {
                index += self.skip_run(index, false);
                continue;
            }
            let start = index;
            while index < self.cluster_count && self.is_used(index) {
                index += self.skip_run(index, true);
            }
            used.push((start, index - start));
        }
        used
    }

    fn skip_run(&self, index: u64, used: bool) -> u64 {
        if !index.is_multiple_of(64) {
            return 1;
        }
        let word = self.words.get((index / 64) as usize).copied().unwrap_or(0);
        let solid = if used { u64::MAX } else { 0 };
        if word == solid {
            64u64.min(self.cluster_count - index)
        } else {
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLUSTER: u64 = 4096;

    fn extent(vcn: u64, lcn: u64, clusters: u64) -> FileExtent {
        FileExtent { vcn, lcn, clusters }
    }

    fn file(id: u64, name: &str, extents: Vec<FileExtent>, movable: bool) -> VolumeFile {
        VolumeFile {
            id,
            name: name.to_string(),
            is_image: is_image_file_name(name),
            extents,
            movable,
        }
    }

    fn bitmap(count: u64, files: &[VolumeFile]) -> ClusterBitmap {
        let mut bitmap = ClusterBitmap::new(count);
        for item in files {
            for extent in &item.extents {
                bitmap.set_used(extent.lcn, extent.clusters);
            }
        }
        bitmap
    }

    fn ready(plan: &ClearPlan) -> (u64, &[PlannedMove]) {
        match plan {
            ClearPlan::Ready { target_lcn, moves } => (*target_lcn, moves),
            ClearPlan::UnableToClear { reason, .. } => panic!("expected a plan, got {reason}"),
        }
    }

    fn unable(plan: &ClearPlan) -> &str {
        match plan {
            ClearPlan::UnableToClear { reason, .. } => reason,
            ClearPlan::Ready { .. } => panic!("expected UnableToClear"),
        }
    }

    fn assert_images_hold(
        bitmap: &ClusterBitmap,
        files: &[VolumeFile],
        moves: &[PlannedMove],
        needed: u64,
    ) {
        let check = check_placement(bitmap, files, moves, needed).expect("replay");
        let moved: BTreeSet<u64> = moves.iter().map(|step| step.file_id).collect();
        for item in files {
            let landed = check
                .files
                .iter()
                .find(|file| file.id == item.id)
                .expect("file");
            assert_eq!(landed.clusters, item.cluster_count(), "{}", item.name);
            if item.is_image && moved.contains(&item.id) {
                assert_eq!(landed.fragments, 1, "{}", item.name);
            }
            if item.is_image && !moved.contains(&item.id) && fragment_count_of(item) == 1 {
                assert_eq!(landed.fragments, 1, "{}", item.name);
            }
        }
    }

    fn fragment_count_of(file: &VolumeFile) -> u32 {
        let extents: Vec<SimExtent> = file
            .extents
            .iter()
            .map(|extent| SimExtent {
                vcn: extent.vcn,
                lcn: extent.lcn,
                clusters: extent.clusters,
            })
            .collect();
        fragment_count(&extents)
    }

    #[test]
    fn image_extensions_are_case_insensitive() {
        for name in [
            "disk.vhd",
            "Disk.VHD",
            "stick.rmd",
            "boot.IMA",
            "raw.dsk",
            "cd.iso",
            "vm.VMDK",
            "big.vhdx",
            "copy.img",
        ] {
            assert!(is_image_file_name(name), "{name}");
        }
        assert!(!is_image_file_name("notes.txt"));
        assert!(!is_image_file_name("archive.vhd.txt"));
        assert!(!is_image_file_name("vhd"));
    }

    #[test]
    fn existing_free_run_needs_no_moves() {
        let files = vec![file(1, "notes.txt", vec![extent(0, 0, 4)], true)];
        let bitmap = bitmap(16, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 8, &files);
        let (target, moves) = ready(&plan);
        assert_eq!(target, 4);
        assert!(moves.is_empty());
    }

    #[test]
    fn blocking_non_image_moves_to_one_run_outside_the_window() {
        let files = vec![
            file(1, "notes.txt", vec![extent(0, 0, 3)], true),
            file(2, "pagefile.sys", vec![extent(0, 6, 3)], false),
        ];
        let bitmap = bitmap(12, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 6, &files);
        let (target, moves) = ready(&plan);
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].file_id, 1);
        assert_eq!(moves[0].cluster_count, 3);
        assert_eq!(moves[0].dest_lcn, 9);
        let check = check_placement(&bitmap, &files, moves, 6).unwrap();
        assert_eq!(check.first_adequate_lcn, Some(target));
        assert!(check.largest_free_clusters >= 6);
    }

    #[test]
    fn blocking_image_moves_only_into_one_extent() {
        for name in ["disk.vhd", "stick.RMD", "boot.ima", "cd.ISO"] {
            let files = vec![
                file(1, name, vec![extent(0, 0, 4)], true),
                file(2, "pagefile.sys", vec![extent(0, 6, 2)], false),
                file(3, "hiberfil.sys", vec![extent(0, 12, 4)], false),
            ];
            let bitmap = bitmap(16, &files);
            let plan = plan_contiguous_space(&bitmap, CLUSTER, 6, &files);
            let (_, moves) = ready(&plan);
            assert!(moves.iter().all(|step| step.file_id == 1), "{name}");
            assert_images_hold(&bitmap, &files, moves, 6);
            let check = check_placement(&bitmap, &files, moves, 6).unwrap();
            let image = check.files.iter().find(|file| file.id == 1).unwrap();
            assert_eq!(image.fragments, 1, "{name}");
            assert_eq!(image.runs, vec![(8, 4)], "{name}");
        }
    }

    #[test]
    fn blocking_image_is_not_split_across_small_runs() {
        let files = vec![
            file(1, "disk.vhd", vec![extent(0, 0, 4)], true),
            file(2, "pagefile.sys", vec![extent(0, 6, 2)], false),
            file(3, "hiberfil.sys", vec![extent(0, 10, 6)], false),
        ];
        let bitmap = bitmap(16, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 4, &files);
        let reason = unable(&plan);
        assert!(reason.contains("image"), "{reason}");
        match &plan {
            ClearPlan::UnableToClear {
                largest_free_clusters,
                needed_clusters,
                ..
            } => {
                assert_eq!(*largest_free_clusters, 2);
                assert_eq!(*needed_clusters, 4);
            }
            ClearPlan::Ready { .. } => unreachable!(),
        }
    }

    #[test]
    fn non_image_may_split_across_smaller_free_runs() {
        let files = vec![
            file(1, "notes.txt", vec![extent(0, 0, 4)], true),
            file(2, "pagefile.sys", vec![extent(0, 6, 2)], false),
            file(3, "hiberfil.sys", vec![extent(0, 10, 6)], false),
        ];
        let bitmap = bitmap(16, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 4, &files);
        let (_, moves) = ready(&plan);
        assert!(moves.len() >= 2);
        assert!(moves.iter().all(|step| step.file_id == 1));
        let mut dests: Vec<(u64, u64)> = moves
            .iter()
            .map(|step| (step.dest_lcn, step.cluster_count))
            .collect();
        dests.sort();
        assert_eq!(dests, vec![(4, 2), (8, 2)]);
        let check = check_placement(&bitmap, &files, moves, 4).unwrap();
        assert!(check.first_adequate_lcn.is_some());
        let notes = check.files.iter().find(|file| file.id == 1).unwrap();
        assert!(notes.fragments > 1);
    }

    #[test]
    fn unmovable_window_is_skipped() {
        let files = vec![
            file(1, "pagefile.sys", vec![extent(0, 0, 4)], false),
            file(2, "notes.txt", vec![extent(0, 4, 3)], true),
            file(3, "hiberfil.sys", vec![extent(0, 8, 2)], false),
        ];
        let bitmap = bitmap(13, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 4, &files);
        let (_, moves) = ready(&plan);
        assert!(moves.iter().all(|step| step.file_id == 2));
        assert_eq!(moves[0].dest_lcn, 10);
        let check = check_placement(&bitmap, &files, moves, 4).unwrap();
        assert!(check.first_adequate_lcn.is_some());
        let system = check.files.iter().find(|file| file.id == 1).unwrap();
        assert_eq!(system.runs, vec![(0, 4)]);
    }

    #[test]
    fn fully_unmovable_volume_cannot_be_cleared() {
        let files = vec![
            file(1, "pagefile.sys", vec![extent(0, 0, 4)], false),
            file(2, "hiberfil.sys", vec![extent(0, 6, 4)], false),
        ];
        let bitmap = bitmap(12, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 4, &files);
        let reason = unable(&plan);
        assert!(reason.contains("unmovable"), "{reason}");
    }

    #[test]
    fn blocking_files_do_not_share_destination_clusters() {
        let files = vec![
            file(1, "a.txt", vec![extent(0, 0, 3)], true),
            file(2, "b.txt", vec![extent(0, 3, 3)], true),
            file(3, "pagefile.sys", vec![extent(0, 6, 3)], false),
            file(4, "hiberfil.sys", vec![extent(0, 12, 1)], false),
            file(5, "swapfile.sys", vec![extent(0, 16, 2)], false),
        ];
        let bitmap = bitmap(18, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 6, &files);
        let (_, moves) = ready(&plan);
        assert_eq!(moves.len(), 2);
        let mut ranges: Vec<(u64, u64)> = moves
            .iter()
            .map(|step| (step.dest_lcn, step.dest_lcn + step.cluster_count))
            .collect();
        ranges.sort();
        assert!(ranges[0].1 <= ranges[1].0);
        let check = check_placement(&bitmap, &files, moves, 6).unwrap();
        assert!(check.first_adequate_lcn.is_some());
    }

    #[test]
    fn cheaper_window_is_chosen_over_a_larger_move() {
        let files = vec![
            file(1, "big.bin", vec![extent(0, 0, 3)], true),
            file(2, "pagefile.sys", vec![extent(0, 4, 2)], false),
            file(3, "small.bin", vec![extent(0, 6, 2)], true),
            file(4, "hiberfil.sys", vec![extent(0, 10, 2)], false),
            file(5, "swapfile.sys", vec![extent(0, 15, 1)], false),
        ];
        let bitmap = bitmap(16, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 4, &files);
        let (_, moves) = ready(&plan);
        assert!(moves.iter().all(|step| step.file_id == 3), "{moves:?}");
        let check = check_placement(&bitmap, &files, moves, 4).unwrap();
        assert!(check.first_adequate_lcn.is_some());
    }

    #[test]
    fn image_may_park_temporarily_and_must_finish_contiguous() {
        let files = vec![
            file(1, "disk.vhd", vec![extent(0, 0, 2), extent(2, 4, 2)], true),
            file(2, "data.bin", vec![extent(0, 2, 2)], true),
            file(3, "pagefile.sys", vec![extent(0, 8, 2)], false),
            file(4, "hiberfil.sys", vec![extent(0, 12, 2)], false),
        ];
        let bitmap = bitmap(16, &files);
        let plan = plan_contiguous_space(&bitmap, CLUSTER, 4, &files);
        let (_, moves) = ready(&plan);
        let image_moves = moves.iter().filter(|step| step.file_id == 1).count();
        assert!(image_moves > 2, "{moves:?}");
        assert_images_hold(&bitmap, &files, moves, 4);
        let check = check_placement(&bitmap, &files, moves, 4).unwrap();
        assert!(check.first_adequate_lcn.is_some());
        let image = check.files.iter().find(|file| file.id == 1).unwrap();
        assert_eq!(image.fragments, 1);
        assert_eq!(image.clusters, 4);
    }

    #[test]
    fn defrag_moves_only_the_target_into_an_existing_run() {
        let files = vec![
            file(1, "disk.vhd", vec![extent(0, 0, 2), extent(2, 3, 2)], true),
            file(2, "other.iso", vec![extent(0, 6, 4)], true),
        ];
        let bitmap = bitmap(20, &files);
        let plan = plan_defragment(&bitmap, CLUSTER, &files, 1);
        let (target, moves) = ready(&plan);
        assert_eq!(target, 10);
        assert!(moves.iter().all(|step| step.file_id == 1));
        assert_images_hold(&bitmap, &files, moves, 4);
        let check = check_placement(&bitmap, &files, moves, 4).unwrap();
        let other = check.files.iter().find(|file| file.id == 2).unwrap();
        assert_eq!(other.runs, vec![(6, 4)]);
        let disk = check.files.iter().find(|file| file.id == 1).unwrap();
        assert_eq!(disk.fragments, 1);
    }

    #[test]
    fn defrag_refuses_to_split_another_image() {
        let files = vec![
            file(1, "disk.vhd", vec![extent(0, 0, 2), extent(2, 6, 2)], true),
            file(2, "other.iso", vec![extent(0, 2, 4)], true),
            file(3, "pagefile.sys", vec![extent(0, 10, 2)], false),
            file(4, "hiberfil.sys", vec![extent(0, 12, 4)], false),
        ];
        let bitmap = bitmap(16, &files);
        let plan = plan_defragment(&bitmap, CLUSTER, &files, 1);
        let reason = unable(&plan);
        assert!(reason.contains("image"), "{reason}");
    }

    #[test]
    fn defrag_keeps_another_image_intact_while_parking_the_target() {
        let files = vec![
            file(1, "disk.vhd", vec![extent(0, 0, 2), extent(2, 4, 2)], true),
            file(2, "other.iso", vec![extent(0, 2, 2)], true),
            file(3, "pagefile.sys", vec![extent(0, 8, 2)], false),
            file(4, "hiberfil.sys", vec![extent(0, 12, 2)], false),
        ];
        let bitmap = bitmap(16, &files);
        let plan = plan_defragment(&bitmap, CLUSTER, &files, 1);
        let (_, moves) = ready(&plan);
        assert!(moves.iter().all(|step| step.file_id != 2), "{moves:?}");
        assert_images_hold(&bitmap, &files, moves, 4);
        let check = check_placement(&bitmap, &files, moves, 4).unwrap();
        let other = check.files.iter().find(|file| file.id == 2).unwrap();
        assert_eq!(other.fragments, 1);
        assert_eq!(other.runs, vec![(2, 2)]);
        let disk = check.files.iter().find(|file| file.id == 1).unwrap();
        assert_eq!(disk.fragments, 1);
    }

    #[test]
    fn bitmap_free_run_matches_windows_bit_order() {
        // Clusters 0-3 allocated (low nibble), then 8 free.
        let bitmap = ClusterBitmap::from_allocated_bits(12, &[0x0F]);
        assert!(bitmap.is_used(0));
        assert!(bitmap.is_used(3));
        assert!(!bitmap.is_used(4));
        assert_eq!(bitmap.first_free_run(8), Some(4));
        assert_eq!(bitmap.largest_free_run(), 8);
        assert!(bitmap.first_free_run(9).is_none());
    }
}
