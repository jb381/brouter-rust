//! Criterion microbenchmarks for `brouter-util` hot paths:
//! CheapRuler geodesics, CRC-32, bit/byte coders, `MixReader`, escaping helpers,
//! and `ByteArrayUnifier`.

use std::hint::black_box;
use std::io::Cursor;

use brouter_util::{
    BitReader, BitWriter, ByteArrayUnifier, ByteReader, ByteWriter, MixReader, RawCoord, SegmentGeo,
    calc_angle, crc32, crc32_update, destination, direction_diff, distance, escape_json,
    escape_xml10, lon_lat_to_meter_scales,
};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

fn bench_geo(c: &mut Criterion) {
    const COUNT: usize = 4096;
    let coords: Vec<RawCoord> = (0..COUNT)
        .map(|i| {
            let col = (i % 64) as i32;
            let row = (i / 64) as i32;
            RawCoord::new(
                188_700_000 + col * 1_250,
                140_000_000 + row * 1_250,
            )
        })
        .collect();
    let targets: Vec<RawCoord> = (0..COUNT)
        .map(|i| {
            let col = (i % 64) as i32;
            let row = (i / 64) as i32;
            RawCoord::new(
                188_700_650 + col * 1_250,
                140_000_420 + row * 1_250,
            )
        })
        .collect();
    let triples: Vec<(RawCoord, RawCoord, RawCoord)> = (0..COUNT)
        .map(|i| {
            let p0 = coords[i];
            let p1 = coords[(i * 7 + 1) % COUNT];
            let p2 = coords[(i * 13 + 2) % COUNT];
            (p0, p1, p2)
        })
        .collect();
    let bearings: Vec<(f64, f64)> = (0..COUNT)
        .map(|i| ((i as f64 * 0.37) % 360.0, (i as f64 * 1.91) % 360.0))
        .collect();

    let scales = lon_lat_to_meter_scales(140_000_000);
    let geos: Vec<SegmentGeo> = (0..COUNT)
        .map(|i| {
            let p1 = coords[i];
            let p2 = coords[(i * 5 + 3) % COUNT];
            SegmentGeo::new(p1, p2, scales[0], scales[1])
        })
        .collect();

    let mut group = c.benchmark_group("geo");
    group.throughput(Throughput::Elements(COUNT as u64));

    group.bench_function("distance", |b| {
        b.iter(|| {
            let mut sum = 0.0f64;
            for (a, t) in coords.iter().zip(&targets) {
                sum += distance(
                    black_box(a.ilon),
                    black_box(a.ilat),
                    black_box(t.ilon),
                    black_box(t.ilat),
                );
            }
            black_box(sum)
        });
    });

    group.bench_function("destination", |b| {
        b.iter(|| {
            let mut sum = 0i64;
            for (i, a) in coords.iter().enumerate() {
                let (lon, lat) = destination(
                    black_box(a.ilon),
                    black_box(a.ilat),
                    250.0 + (i % 100) as f64,
                    (i as f64 * 3.0) % 360.0,
                );
                sum += i64::from(lon) + i64::from(lat);
            }
            black_box(sum)
        });
    });

    group.bench_function("calc_angle", |b| {
        b.iter(|| {
            let mut sum = 0.0f64;
            for &(p0, p1, p2) in &triples {
                sum += calc_angle(
                    black_box(p0.ilon),
                    black_box(p0.ilat),
                    black_box(p1.ilon),
                    black_box(p1.ilat),
                    black_box(p2.ilon),
                    black_box(p2.ilat),
                )
                .angle_deg;
            }
            black_box(sum)
        });
    });

    group.bench_function("direction_diff", |b| {
        b.iter(|| {
            let mut sum = 0.0f64;
            for &(a, c) in &bearings {
                sum += direction_diff(black_box(a), black_box(c));
            }
            black_box(sum)
        });
    });

    group.throughput(Throughput::Elements((COUNT / 2) as u64));
    group.bench_function("segment_geo_new", |b| {
        b.iter(|| {
            let mut sum = 0.0f64;
            for chunk in coords.as_chunks::<2>().0 {
                let seg = SegmentGeo::new(
                    black_box(chunk[0]),
                    black_box(chunk[1]),
                    scales[0],
                    scales[1],
                );
                sum += seg.d2;
            }
            black_box(sum)
        });
    });

    group.throughput(Throughput::Elements(COUNT as u64));
    group.bench_function("segment_geo_d", |b| {
        b.iter(|| {
            let mut sum = 0.0f64;
            for seg in &geos {
                sum += black_box(seg).d();
            }
            black_box(sum)
        });
    });

    group.bench_function("segment_geo_project_point", |b| {
        b.iter(|| {
            let mut sum = 0.0f64;
            for (seg, target) in geos.iter().zip(&targets) {
                if let Some(proj) = black_box(seg).project_point(black_box(*target), 250.0, true) {
                    sum += proj.radius;
                }
            }
            black_box(sum)
        });
    });

    group.finish();
}

fn bench_crc32(c: &mut Criterion) {
    let mut group = c.benchmark_group("crc32");
    for size in [64usize, 4096, 256 * 1024] {
        let buf: Vec<u8> = (0..size)
            .map(|i| ((i * 131 + 17) ^ (i >> 3)) as u8)
            .collect();
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::new("crc32", size), &buf, |b, data| {
            b.iter(|| black_box(crc32(black_box(data.as_slice()))));
        });
        group.bench_with_input(
            BenchmarkId::new("crc32_update", size),
            &buf,
            |b, data| {
                b.iter(|| {
                    black_box(crc32_update(0xffff_ffff, black_box(data.as_slice())))
                });
            },
        );
    }
    group.finish();
}

fn bench_bit_and_byte_coders(c: &mut Criterion) {
    const COUNT: usize = 1024;
    let values: Vec<u32> = (0..COUNT)
        .map(|i| {
            let i = i as u32;
            match i % 4 {
                0 => i,
                1 => i * 31,
                2 => i * 1021,
                _ => i * 65537,
            }
        })
        .collect();
    let bounded: Vec<(u32, u32)> = (0..COUNT)
        .map(|i| {
            let max = (i as u32 % 255) + 1;
            (max, (i as u32 * 7) % max)
        })
        .collect();
    let signed: Vec<i32> = (0..COUNT)
        .map(|i| {
            let i = i as i32;
            if i % 3 == 0 {
                -i * 19
            } else {
                i * 7 + 3
            }
        })
        .collect();

    let mut var_writer = BitWriter::with_capacity(4096);
    for &v in &values {
        var_writer.encode_var_bits(v);
    }
    let var_bytes = var_writer.finish();

    let mut bounded_writer = BitWriter::with_capacity(4096);
    for &(max, v) in &bounded {
        bounded_writer.encode_bounded(max, v);
    }
    let bounded_bytes = bounded_writer.finish();

    let mut byte_writer = ByteWriter::with_capacity(4096);
    for &v in &values {
        byte_writer.write_var_u32(v);
    }
    for &v in &signed {
        byte_writer.write_var_i32(v);
    }
    let byte_bytes = byte_writer.into_vec();

    let mixed_bytes = {
        let mut w = BitWriter::new();
        for i in 0..COUNT {
            w.encode_bit(false);
            w.encode_var_bits((i % 17) as u32);
            w.encode_var_bits(0);
        }
        w.finish()
    };

    {
        let mut group = c.benchmark_group("bit_coder");
        group.throughput(Throughput::Elements(COUNT as u64));

        group.bench_function("encode_var_bits", |b| {
            b.iter(|| {
                let mut w = BitWriter::with_capacity(4096);
                for &v in &values {
                    w.encode_var_bits(black_box(v));
                }
                black_box(w.finish().len())
            });
        });
        group.bench_function("decode_var_bits", |b| {
            b.iter(|| {
                let mut r = BitReader::new(black_box(&var_bytes));
                let mut sum = 0u64;
                for _ in 0..COUNT {
                    sum = sum.wrapping_add(u64::from(r.decode_var_bits()));
                }
                black_box(sum)
            });
        });
        group.bench_function("encode_bounded", |b| {
            b.iter(|| {
                let mut w = BitWriter::with_capacity(4096);
                for &(max, v) in &bounded {
                    w.encode_bounded(black_box(max), black_box(v));
                }
                black_box(w.finish().len())
            });
        });
        group.bench_function("decode_bounded", |b| {
            b.iter(|| {
                let mut r = BitReader::new(black_box(&bounded_bytes));
                let mut sum = 0u64;
                for &(max, _) in &bounded {
                    sum += u64::from(r.decode_bounded(black_box(max)));
                }
                black_box(sum)
            });
        });
        group.finish();
    }

    {
        let mut group = c.benchmark_group("byte_coder");
        group.throughput(Throughput::Elements((COUNT * 2) as u64));

        group.bench_function("write_varints", |b| {
            b.iter(|| {
                let mut w = ByteWriter::with_capacity(4096);
                for &v in &values {
                    w.write_var_u32(black_box(v));
                }
                for &v in &signed {
                    w.write_var_i32(black_box(v));
                }
                black_box(w.len())
            });
        });

        group.bench_function("read_varints", |b| {
            b.iter(|| {
                let mut r = ByteReader::new(black_box(byte_bytes.as_slice()));
                let mut sum = 0i64;
                for _ in 0..COUNT {
                    sum += i64::from(r.read_var_u32().expect("var_u32"));
                }
                for _ in 0..COUNT {
                    sum += i64::from(r.read_var_i32().expect("var_i32"));
                }
                black_box(sum)
            });
        });

        group.finish();
    }

    {
        let mut group = c.benchmark_group("mix_reader");
        group.throughput(Throughput::Elements(COUNT as u64));
        group.bench_function("read_mixed", |b| {
            b.iter(|| {
                let mut r = MixReader::new(Cursor::new(black_box(mixed_bytes.as_slice())));
                let mut sum = 0i64;
                for _ in 0..COUNT {
                    sum = sum.wrapping_add(i64::from(r.read_mixed().expect("mixed")));
                }
                black_box(sum)
            });
        });
        group.finish();
    }
}

fn bench_escapes_and_unifier(c: &mut Criterion) {
    const COUNT: usize = 512;
    let plain: Vec<String> = (0..COUNT)
        .map(|i| format!("highway=cycleway surface=asphalt name=Rue de l'Etoile {i}"))
        .collect();
    let special: Vec<String> = (0..COUNT)
        .map(|i| {
            format!(
                "name=\"Cafe & <Bar>\"\\tab\t\ncontrol\x01 snowman\u{2603} {i}"
            )
        })
        .collect();
    let tags: Vec<Vec<u8>> = (0..COUNT)
        .map(|i| {
            let mut w = BitWriter::new();
            w.encode_var_bits(1 + (i as u32 % 11));
            w.encode_var_bits(2 + (i as u32 % 29));
            w.encode_var_bits(0);
            w.finish()
        })
        .collect();

    let mut group = c.benchmark_group("escape");
    group.throughput(Throughput::Elements(COUNT as u64));

    group.bench_function("escape_json_plain", |b| {
        b.iter(|| {
            let mut total = 0usize;
            for s in &plain {
                total += escape_json(black_box(s.as_str())).len();
            }
            black_box(total)
        });
    });
    group.bench_function("escape_json_special", |b| {
        b.iter(|| {
            let mut total = 0usize;
            for s in &special {
                total += escape_json(black_box(s.as_str())).len();
            }
            black_box(total)
        });
    });
    group.bench_function("escape_xml10_plain", |b| {
        b.iter(|| {
            let mut total = 0usize;
            for s in &plain {
                total += escape_xml10(black_box(s.as_str())).len();
            }
            black_box(total)
        });
    });
    group.bench_function("escape_xml10_special", |b| {
        b.iter(|| {
            let mut total = 0usize;
            for s in &special {
                total += escape_xml10(black_box(s.as_str())).len();
            }
            black_box(total)
        });
    });
    group.finish();

    let mut group = c.benchmark_group("byte_array_unifier");
    group.throughput(Throughput::Elements(COUNT as u64));

    group.bench_function("unify_hits", |b| {
        let mut unifier = ByteArrayUnifier::new();
        for tag in &tags {
            let _ = unifier.unify(tag);
        }
        b.iter(|| {
            let mut total = 0usize;
            for tag in &tags {
                total += unifier.unify(black_box(tag.as_slice())).len();
            }
            black_box(total)
        });
    });

    group.bench_function("unify_inserts_512", |b| {
        b.iter(|| {
            let mut unifier = ByteArrayUnifier::new();
            for tag in &tags {
                let arc = unifier.unify(black_box(tag.as_slice()));
                black_box(arc.len());
            }
            black_box(unifier.len())
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_geo,
    bench_crc32,
    bench_bit_and_byte_coders,
    bench_escapes_and_unifier
);
criterion_main!(benches);
