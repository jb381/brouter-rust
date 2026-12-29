//! Property-based round-trip and adversarial fuzz-resilience tests for `brouter-codec`.

use brouter_codec::{
    MicroCache, MicroCacheBuilder, NoisyDiffDecoder, NoisyDiffEncoder, StatBitReader,
    StatBitWriter, TagValueDecoder, TagValueEncoder,
};
use brouter_util::{ByteArrayUnifier, RawCoord};

/// Deterministic SplitMix64 PRNG (zero extra dependencies, 100% reproducible in CI).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range_u32(&mut self, max_excl: u32) -> u32 {
        (self.next_u64() % u64::from(max_excl.max(1))) as u32
    }

    fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = (i64::from(hi) - i64::from(lo) + 1).max(1) as u64;
        (i64::from(lo) + (self.next_u64() % span) as i64) as i32
    }
}

#[test]
fn stat_coder_randomized_round_trips() {
    let mut rng = Rng::new(0xC0DE_C001);

    for trial in 0..100 {
        let mut w = StatBitWriter::with_capacity(512);
        let noisy_bits = rng.range_u32(8);
        let count = 5 + rng.range_u32(40) as usize;

        let mut noisy_vals = Vec::with_capacity(count);
        for _ in 0..count {
            let v = rng.range_u32(50_000);
            noisy_vals.push(v);
            w.encode_noisy_number(v, noisy_bits);
        }

        let mut diffs = Vec::with_capacity(count);
        for _ in 0..count {
            let d = rng.range_i32(-20_000, 20_000);
            diffs.push(d);
            w.encode_noisy_diff(d, noisy_bits);
        }

        let mut preds = Vec::with_capacity(count);
        for _ in 0..count {
            let pred = rng.range_i32(-5_000, 5_000);
            let actual = pred + rng.range_i32(-500, 500);
            preds.push((actual, pred));
            w.encode_predicted_value(actual, pred);
        }

        let mut sorted: Vec<u32> = (0..count).map(|_| rng.range_u32(1 << 24)).collect();
        sorted.sort_unstable();
        sorted.dedup();
        w.encode_noisy_number(sorted.len() as u32, 4);
        w.encode_sorted_array(&sorted, 1 << 23);

        let bytes = w.finish();
        let mut r = StatBitReader::new(&bytes);

        for (i, &expected) in noisy_vals.iter().enumerate() {
            assert_eq!(
                r.decode_noisy_number(noisy_bits),
                expected,
                "trial {trial} noisy_number[{i}]"
            );
        }
        for (i, &expected) in diffs.iter().enumerate() {
            assert_eq!(
                r.decode_noisy_diff(noisy_bits),
                expected,
                "trial {trial} noisy_diff[{i}]"
            );
        }
        for (i, &(expected, pred)) in preds.iter().enumerate() {
            assert_eq!(
                r.decode_predicted_value(pred),
                expected,
                "trial {trial} predicted[{i}]"
            );
        }
        let slen = r.decode_noisy_number(4) as usize;
        assert_eq!(slen, sorted.len(), "trial {trial} sorted len");
        let mut decoded_sorted = vec![0u32; slen];
        r.decode_sorted_array(&mut decoded_sorted, 23);
        assert_eq!(decoded_sorted, sorted, "trial {trial} sorted_array");
    }
}

#[test]
fn noisy_diff_and_tag_value_two_pass_round_trip() {
    let mut rng = Rng::new(0x7A65_5EED);
    let mut unifier = ByteArrayUnifier::new();
    let vocab: Vec<Vec<u8>> = (0..12)
        .map(|i| {
            let mut bw = brouter_util::BitWriter::new();
            bw.encode_var_bits((i as u32) + 1);
            bw.encode_var_bits((i as u32) * 3 + 2);
            bw.encode_var_bits(2);
            bw.encode_var_bits((i as u32) + 5);
            bw.encode_var_bits(0);
            bw.finish()
        })
        .collect();

    for trial in 0..60 {
        let mut values = Vec::new();
        let mut tags = Vec::new();
        let n = 10 + rng.range_u32(50) as usize;
        for _ in 0..n {
            values.push(rng.range_i32(-4096, 4096));
            let t = if rng.range_u32(5) == 0 {
                None
            } else {
                let idx = rng.range_u32(vocab.len() as u32) as usize;
                Some(vocab[idx].as_slice())
            };
            tags.push(t);
        }

        let mut enc_diff = NoisyDiffEncoder::new();
        let mut enc_tags = TagValueEncoder::new();
        let mut bytes = Vec::new();

        for pass in 1..=3 {
            let mut w = StatBitWriter::with_capacity(256);
            enc_tags.begin_pass(w.inner_mut());
            enc_diff.begin_pass(&mut w);
            for &v in &values {
                enc_diff.encode_signed(v, &mut w);
            }
            for &t in &tags {
                let unified = t.map(|b| unifier.unify(b));
                enc_tags.encode_tag_value_set(unified.as_deref(), w.inner_mut());
            }
            if pass == 3 {
                bytes = w.finish();
            }
        }
        let mut r = StatBitReader::new(&bytes);
        let dec_tags = TagValueDecoder::try_from_reader(r.inner_mut(), None).expect("tag decoder");
        let dec_diff = NoisyDiffDecoder::from_reader(&mut r).expect("diff decoder");

        for (i, &expected) in values.iter().enumerate() {
            assert_eq!(
                dec_diff.decode_signed(&mut r),
                expected,
                "trial {trial} diff[{i}]"
            );
        }
        for (i, &expected) in tags.iter().enumerate() {
            let got = dec_tags.decode_tag_value_set(r.inner_mut());
            assert_eq!(
                got.map(|tv| tv.data.as_ref()),
                expected,
                "trial {trial} tag[{i}]"
            );
        }
    }
}

#[test]
fn micro_cache_randomized_topologies_round_trip() {
    let mut rng = Rng::new(0xB10C_CAFE);
    let divisor = 32;
    let cell = 1_000_000 / divisor;
    let lon_idx = 188 * divisor + 10;
    let lat_idx = 140 * divisor + 5;
    let base_lon = lon_idx * cell;
    let base_lat = lat_idx * cell;

    let make_tags = |pairs: &[(u32, u32)]| -> Vec<u8> {
        let mut bw = brouter_util::BitWriter::new();
        let mut last = 0u32;
        for &(k, v) in pairs {
            bw.encode_var_bits(k - last);
            bw.encode_var_bits(v);
            last = k;
        }
        bw.encode_var_bits(0);
        bw.finish()
    };
    let tag_vecs = [
        make_tags(&[(1, 2)]),
        make_tags(&[(1, 3), (4, 1)]),
        make_tags(&[(2, 5)]),
        make_tags(&[(3, 7), (8, 2)]),
    ];
    let tag_sets: [&[u8]; 4] = [
        &tag_vecs[0],
        &tag_vecs[1],
        &tag_vecs[2],
        &tag_vecs[3],
    ];

    for trial in 0..40 {
        let n_nodes = 3 + rng.range_u32(18) as usize;
        let mut coords = Vec::with_capacity(n_nodes);
        for _ in 0..n_nodes {
            let c = RawCoord::new(
                base_lon + rng.range_i32(100, cell - 100),
                base_lat + rng.range_i32(100, cell - 100),
            );
            if !coords.contains(&c) {
                coords.push(c);
            }
        }
        let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
        let mut order: Vec<(u32, usize)> = coords
            .iter()
            .enumerate()
            .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
            .collect();
        order.sort_by_key(|&(id, _)| id);

        let elevs: Vec<i16> = (0..coords.len())
            .map(|_| rng.range_i32(200, 4000) as i16)
            .collect();

        // Build random undirected chain + chords between ordered nodes
        let mut edges: Vec<(usize, usize, &[u8])> = Vec::new();
        for i in 0..order.len().saturating_sub(1) {
            let u = order[i].1;
            let v = order[i + 1].1;
            let t = tag_sets[rng.range_u32(tag_sets.len() as u32) as usize];
            edges.push((u, v, t));
        }
        for _ in 0..(order.len() / 2) {
            let a = rng.range_u32(order.len() as u32) as usize;
            let b = rng.range_u32(order.len() as u32) as usize;
            if a < b {
                let u = order[a].1;
                let v = order[b].1;
                if !edges.iter().any(|&(x, y, _)| (x == u && y == v) || (x == v && y == u)) {
                    let t = tag_sets[rng.range_u32(tag_sets.len() as u32) as usize];
                    edges.push((u, v, t));
                }
            }
        }

        for &(_, orig) in &order {
            let c = coords[orig];
            {
                let w = builder.writer_mut();
                w.write_bool(false);
                w.write_i16(elevs[orig]);
                w.write_var_bytes(None);

                for &(u, v, tags) in &edges {
                    if u == orig {
                        let tc = coords[v];
                        let ph = w.write_size_placeholder();
                        w.write_var_i32(tc.ilon - c.ilon);
                        w.write_var_i32(tc.ilat - c.ilat);
                        w.write_mode_and_desc(false, Some(tags));
                        w.inject_size(ph);
                    } else if v == orig {
                        let tc = coords[u];
                        let ph = w.write_size_placeholder();
                        w.write_var_i32(tc.ilon - c.ilon);
                        w.write_var_i32(tc.ilat - c.ilat);
                        w.write_mode_and_desc(true, Some(tags));
                        w.inject_size(ph);
                    }
                }
            }
            builder.finish_node(c.pack_id());
        }

        let mc = builder.finish();
        let encoded = mc.encode().expect("encode micro-cache");
        let decoded = MicroCache::decode(&encoded, lon_idx, lat_idx, divisor, None, None)
            .unwrap_or_else(|e| panic!("trial {trial} decode failed: {e}"));
        assert_eq!(decoded.len(), coords.len(), "trial {trial} node count");

        // Verify every node's coordinate, elevation, and incident edge targets/tags survive round-trip
        for (orig, &c) in coords.iter().enumerate() {
            let raw = decoded
                .get_node(c.pack_id())
                .unwrap_or_else(|| panic!("trial {trial} missing node {orig}"));
            let mut r = brouter_util::ByteReader::new(raw);
            let has_tr = r.read_bool().expect("tr flag");
            assert!(!has_tr, "trial {trial} unexpected tr on node {orig}");
            let selev = r.read_i16().expect("selev");
            assert_eq!(selev, elevs[orig], "trial {trial} node {orig} selev");
            let node_tags = r.read_var_bytes().expect("node tags");
            assert!(node_tags.is_none(), "trial {trial} unexpected node tags");

            let mut expected_neighbors: Vec<(i32, i32)> = edges
                .iter()
                .filter_map(|&(u, v, _)| {
                    if u == orig {
                        Some((coords[v].ilon - c.ilon, coords[v].ilat - c.ilat))
                    } else if v == orig {
                        Some((coords[u].ilon - c.ilon, coords[u].ilat - c.ilat))
                    } else {
                        None
                    }
                })
                .collect();
            expected_neighbors.sort_unstable();

            let mut decoded_neighbors = Vec::new();
            while r.has_more_data() {
                let link_len = r.read_var_u32().expect("link_len") as usize;
                let link_end = r.position() + link_len;
                let dlon = r.read_var_i32().expect("dlon");
                let dlat = r.read_var_i32().expect("dlat");
                let sizecode = r.read_var_u32().expect("sizecode");
                let is_rev = (sizecode & 1) != 0;
                let desc_len = (sizecode >> 1) as usize;
                let desc = if desc_len > 0 {
                    Some(r.read_bytes(desc_len).expect("desc bytes"))
                } else {
                    None
                };
                if !is_rev {
                    let target_orig = coords
                        .iter()
                        .position(|tc| tc.ilon == c.ilon + dlon && tc.ilat == c.ilat + dlat)
                        .expect("target coord exists");
                    let expected_tags = edges
                        .iter()
                        .find(|&&(u, v, _)| u == orig && v == target_orig)
                        .map(|&(_, _, t)| t)
                        .expect("forward edge exists");
                    assert_eq!(desc, Some(expected_tags), "trial {trial} way tags mismatch");
                }
                decoded_neighbors.push((dlon, dlat));
                assert_eq!(r.position(), link_end, "trial {trial} link framing");
            }
            decoded_neighbors.sort_unstable();
            assert_eq!(
                decoded_neighbors, expected_neighbors,
                "trial {trial} node {orig} adjacency mismatch"
            );
        }
    }
}

#[test]
fn micro_cache_adversarial_fuzz_corpus_never_panics() {
    let mut rng = Rng::new(0xBADF_00D5);

    // 1. Build one valid encoded micro-cache as a seed for bit-flip & truncation mutations
    let divisor = 32;
    let cell = 1_000_000 / divisor;
    let lon_idx = 188 * divisor + 1;
    let lat_idx = 140 * divisor + 1;
    let c0 = RawCoord::new(lon_idx * cell + 500, lat_idx * cell + 500);
    let c1 = RawCoord::new(lon_idx * cell + 1500, lat_idx * cell + 1500);

    let mut b = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
    {
        let w = b.writer_mut();
        w.write_bool(false);
        w.write_i16(400);
        w.write_var_bytes(None);
        let ph = w.write_size_placeholder();
        w.write_var_i32(c1.ilon - c0.ilon);
        w.write_var_i32(c1.ilat - c0.ilat);
        w.write_mode_and_desc(false, Some(&[1, 2, 3]));
        w.inject_size(ph);
    }
    b.finish_node(c0.pack_id());
    {
        let w = b.writer_mut();
        w.write_bool(false);
        w.write_i16(412);
        w.write_var_bytes(None);
        let ph = w.write_size_placeholder();
        w.write_var_i32(c0.ilon - c1.ilon);
        w.write_var_i32(c0.ilat - c1.ilat);
        w.write_mode_and_desc(true, Some(&[1, 2, 3]));
        w.inject_size(ph);
    }
    b.finish_node(c1.pack_id());
    let valid_seed = b.finish().encode().expect("valid seed");

    // Edge-case static buffers
    let static_cases: Vec<Vec<u8>> = vec![
        vec![],
        vec![0],
        vec![0xFF],
        vec![0; 64],
        vec![0xFF; 64],
        vec![0x80; 64],
        vec![0xAA; 128],
    ];
    for buf in &static_cases {
        let _ = MicroCache::decode(buf, lon_idx, lat_idx, divisor, None, None);
    }

    // All prefix truncations of a valid encoded micro-cache
    for cut in 0..valid_seed.len() {
        let _ = MicroCache::decode(&valid_seed[..cut], lon_idx, lat_idx, divisor, None, None);
    }

    // 400 random bit-flip and random-noise buffers
    for i in 0..400 {
        let mut buf = if i % 2 == 0 {
            let mut m = valid_seed.clone();
            let flips = 1 + rng.range_u32(6);
            for _ in 0..flips {
                let idx = rng.range_u32(m.len() as u32) as usize;
                let bit = 1u8 << rng.range_u32(8);
                m[idx] ^= bit;
            }
            m
        } else {
            let len = 1 + rng.range_u32(96) as usize;
            (0..len).map(|_| rng.range_u32(256) as u8).collect()
        };
        let _ = MicroCache::decode(&buf, lon_idx, lat_idx, divisor, None, None);
        // Also test truncated mutation
        if buf.len() > 2 {
            let new_len = rng.range_u32(buf.len() as u32) as usize;
            buf.truncate(new_len);
            let _ = MicroCache::decode(&buf, lon_idx, lat_idx, divisor, None, None);
        }
    }
}
