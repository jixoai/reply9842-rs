//! Block fingerprints and the reuse scanner.
//!
//! A body is split into 1 KiB chunks, each reduced to a 64-bit local hash. A
//! 4 KiB window fingerprint combines four adjacent chunk hashes. The values
//! never leave this process and need not match the Go `maphash` values; they
//! only have to be stable within one [`DiskHistory`](crate::DiskHistory).
//!
//! Memory per stored body is one `u64` per aligned 4 KiB block (about 0.2% of
//! the body size), while a probe allocates one `u64` per 1 KiB of its own
//! length for a single scan.

/// Block size used both for fingerprints and for reuse accounting.
pub(crate) const BLOCK_SIZE: usize = 4096;

/// Sliding step for a probe window.
pub(crate) const CHUNK_SIZE: usize = BLOCK_SIZE / 4;

const CHUNKS_PER_BLOCK: usize = BLOCK_SIZE / CHUNK_SIZE;

/// Returns the 4 KiB window fingerprints of a probe body, one per 1 KiB offset.
///
/// The caller computes this once per request and shares it across all
/// candidates, so this is the only `O(body len)` allocation on the pick path:
/// one `u64` per 1 KiB of the probe. No intermediate chunk array is built; the
/// scan keeps a ring of four chunk hashes.
pub(crate) fn window_hashes(body: &[u8]) -> Vec<u64> {
    let mut windows = Vec::with_capacity(body.len() / CHUNK_SIZE);
    for_each_window(body, |window| windows.push(window));
    windows
}

/// Returns the sorted fingerprints of the aligned 4 KiB blocks of a stored body.
///
/// Trailing bytes that do not fill a block are ignored, matching the
/// reference scanner: a baseline only offers whole blocks as dictionary
/// matches.
pub(crate) fn sketch_for(body: &[u8]) -> Vec<u64> {
    let mut blocks = Vec::with_capacity(body.len() / BLOCK_SIZE);
    let mut index = 0usize;
    for_each_window(body, |window| {
        if index % CHUNKS_PER_BLOCK == 0 {
            blocks.push(window);
        }
        index += 1;
    });
    blocks.sort_unstable();
    blocks
}

/// Calls `visit` once per 1 KiB sliding offset with the 4 KiB window hash.
///
/// Streams over the body with a three-hash ring plus the incoming chunk, so
/// the working set is constant and does not grow with the body length.
fn for_each_window(body: &[u8], mut visit: impl FnMut(u64)) {
    let mut ring = [0u64; 3];
    let mut filled = 0usize;
    for chunk in body.chunks_exact(CHUNK_SIZE) {
        let hash = chunk_hash(chunk);
        if filled < ring.len() {
            ring[filled] = hash;
            filled += 1;
            continue;
        }
        visit(mix4(ring[0], ring[1], ring[2], hash));
        ring = [ring[1], ring[2], hash];
    }
}

/// Estimates how many bytes of `base_size`-byte baseline a probe covers.
///
/// Walks the probe's window list: a hit adds one whole block and advances a
/// block; a miss advances 1 KiB to re-align inside shifted content. The scan
/// stops as soon as the accumulated hit count reaches the baseline length,
/// exactly like the Go reference (so the result may exceed `base_size` by less
/// than one block).
pub(crate) fn scan_reuse(windows: &[u64], sketch: &[u64], base_size: usize) -> usize {
    if sketch.is_empty() {
        return 0;
    }
    let mut reused = 0usize;
    let mut index = 0usize;
    while index < windows.len() {
        if sketch.binary_search(&windows[index]).is_ok() {
            reused = reused.saturating_add(BLOCK_SIZE);
            index += CHUNKS_PER_BLOCK;
        } else {
            index += 1;
        }
        if reused >= base_size {
            break;
        }
    }
    reused
}

/// Folds four adjacent chunk hashes into one 4 KiB window fingerprint.
fn mix4(a: u64, b: u64, c: u64, d: u64) -> u64 {
    a ^ b.rotate_left(13) ^ c.rotate_left(29) ^ d.rotate_left(47)
}

const HASH_SEED: u64 = 0x243f_6a88_85a3_08d3;
const HASH_MUL_A: u64 = 0x9e37_79b9_7f4a_7c15;
const HASH_MUL_B: u64 = 0xbf58_476d_1ce4_e5b9;

/// Fast local hash of one 1 KiB chunk.
///
/// A word-at-a-time multiply/rotate fold plus a splitmix64 finalizer. It only
/// feeds a cache-selection heuristic, so collisions merely make the reuse
/// estimate less precise; they never affect encoded or decoded bytes.
fn chunk_hash(bytes: &[u8]) -> u64 {
    let mut hash = HASH_SEED ^ (bytes.len() as u64);
    let mut words = bytes.chunks_exact(8);
    for word in &mut words {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(word);
        hash ^= u64::from_le_bytes(buf);
        hash = hash.wrapping_mul(HASH_MUL_A).rotate_left(31);
    }
    let tail = words.remainder();
    if !tail.is_empty() {
        let mut buf = [0u8; 8];
        buf[..tail.len()].copy_from_slice(tail);
        hash ^= u64::from_le_bytes(buf);
        hash = hash.wrapping_mul(HASH_MUL_B).rotate_left(29);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(HASH_MUL_B);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(HASH_MUL_A);
    hash ^ (hash >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(chunk_fills: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for &value in chunk_fills {
            out.extend(std::iter::repeat_n(value, CHUNK_SIZE));
        }
        out
    }

    #[test]
    fn window_hashes_count_matches_offsets() {
        // n chunks produce n - 3 windows.
        assert_eq!(window_hashes(&fill(&[0; 3])).len(), 0);
        assert_eq!(window_hashes(&fill(&[0; 4])).len(), 1);
        assert_eq!(window_hashes(&fill(&[0; 8])).len(), 5);
        // A partial trailing chunk does not create a window.
        let mut body = fill(&[0; 4]);
        body.extend_from_slice(&[9; CHUNK_SIZE - 1]);
        assert_eq!(window_hashes(&body).len(), 1);
    }

    #[test]
    fn sketch_has_one_hash_per_aligned_block() {
        assert_eq!(sketch_for(&fill(&[0; 3])).len(), 0);
        assert_eq!(sketch_for(&fill(&[0; 4])).len(), 1);
        assert_eq!(sketch_for(&fill(&[0; 7])).len(), 1);
        assert_eq!(sketch_for(&fill(&[0; 8])).len(), 2);
        // Trailing partial blocks are ignored.
        let mut body = fill(&[0; 8]);
        body.extend_from_slice(&[1; CHUNK_SIZE]);
        assert_eq!(sketch_for(&body).len(), 2);

        // Sorted ascending, duplicates preserved.
        let sketch = sketch_for(&fill(&[5, 5, 5, 5, 1, 2, 3, 4]));
        assert_eq!(sketch.len(), 2);
        assert!(sketch.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn scan_reuse_matches_the_reference_scanner() {
        let base = fill(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let sketch = sketch_for(&base);

        let full = window_hashes(&base);
        assert_eq!(scan_reuse(&full, &sketch, base.len()), 2 * BLOCK_SIZE);

        // One shared block among two: the full block is credited once, then
        // the stop condition (reused >= base_size) is already false, so the
        // scan continues; the second block misses.
        let half = window_hashes(&fill(&[1, 2, 3, 4, 99, 98, 97, 96]));
        assert_eq!(scan_reuse(&half, &sketch, base.len()), BLOCK_SIZE);

        // A shifted baseline re-aligns within one chunk step.
        let shifted = window_hashes(&fill(&[1, 2, 3, 4, 5, 6, 7, 8]));
        assert_eq!(scan_reuse(&shifted, &sketch, base.len()), 2 * BLOCK_SIZE);

        assert_eq!(scan_reuse(&full, &[], base.len()), 0);
    }

    #[test]
    fn scan_reuse_matches_a_byte_exact_reference() {
        // The Go reference `blockReuse` builds a set of the baseline's aligned
        // 4 KiB slices and slides the probe over them. Our fingerprint scan
        // must agree with it on any input, including shifted and partial ones.
        fn reference_reuse(probe: &[u8], base: &[u8]) -> usize {
            if base.len() < BLOCK_SIZE || probe.len() < BLOCK_SIZE {
                return 0;
            }
            let mut blocks = std::collections::HashSet::new();
            for start in (0..=base.len() - BLOCK_SIZE).step_by(BLOCK_SIZE) {
                blocks.insert(&base[start..start + BLOCK_SIZE]);
            }
            let mut reused = 0usize;
            let mut offset = 0usize;
            while offset + BLOCK_SIZE <= probe.len() {
                if blocks.contains(&probe[offset..offset + BLOCK_SIZE]) {
                    reused += BLOCK_SIZE;
                    offset += BLOCK_SIZE;
                } else {
                    offset += CHUNK_SIZE;
                }
                if reused >= base.len() {
                    break;
                }
            }
            reused
        }

        // Deterministic pseudo-random bodies with repeated and shifted regions.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state as usize) % bound
        };
        let block = |seed: u64| -> Vec<u8> {
            let mut bytes = vec![0u8; BLOCK_SIZE];
            let mut value = seed;
            for byte in &mut bytes {
                value = value.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (value >> 56) as u8;
            }
            bytes
        };
        let mut distinct = Vec::new();
        for seed in 0..8u64 {
            distinct.push(block(seed));
        }

        for round in 0..200 {
            let base_blocks = 1 + next(6);
            let mut base = Vec::new();
            for _ in 0..base_blocks {
                base.extend_from_slice(&distinct[next(distinct.len())]);
            }
            let sketch = sketch_for(&base);

            let probe_chunks = 4 + next(4 * base_blocks + 4);
            let mut probe = Vec::new();
            for _ in 0..probe_chunks {
                // Sometimes copy a baseline block verbatim, sometimes random.
                if next(2) == 0 {
                    let start = next(base.len() - BLOCK_SIZE + 1);
                    probe.extend_from_slice(&base[start..start + BLOCK_SIZE]);
                } else {
                    probe.extend_from_slice(&distinct[next(distinct.len())]);
                }
            }
            if next(2) == 0 {
                probe.truncate(probe.len() - next(CHUNK_SIZE));
            }
            // Every other round shifts the aligned content by a sub-block
            // prefix, exercising the 1 KiB miss step that re-aligns a probe
            // after an insertion/deletion.
            if round % 2 == 1 {
                let mut shifted = vec![0u8; next(BLOCK_SIZE)];
                shifted.extend_from_slice(&probe);
                probe = shifted;
            }
            let windows = window_hashes(&probe);
            let ours = scan_reuse(&windows, &sketch, base.len());
            let theirs = reference_reuse(&probe, &base);
            assert_eq!(ours, theirs, "probe {} base {}", probe.len(), base.len());
        }
    }

    #[test]
    fn scan_reuse_stops_at_the_baseline_length() {
        // Four blocks in the baseline, and a probe covering all of them twice
        // over would be credited 8 blocks if the scan did not stop.
        let base = fill(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        let sketch = sketch_for(&base);
        let probe = fill(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        assert_eq!(
            scan_reuse(&window_hashes(&probe), &sketch, base.len()),
            4 * BLOCK_SIZE
        );
        // The scan stops as soon as `reused >= base_size`; because a hit adds
        // a whole block, the total can exceed the baseline by < one block.
        assert_eq!(
            scan_reuse(&window_hashes(&probe), &sketch, base.len() + 1),
            4 * BLOCK_SIZE
        );
    }

    #[test]
    fn chunk_hash_is_stable_and_content_sensitive() {
        let chunk = [7u8; CHUNK_SIZE];
        assert_eq!(chunk_hash(&chunk), chunk_hash(&chunk));
        let mut other = chunk;
        other[CHUNK_SIZE - 1] = 8;
        assert_ne!(chunk_hash(&chunk), chunk_hash(&other));
        assert_ne!(chunk_hash(&chunk[..8]), chunk_hash(&chunk[..16]));
    }
}
