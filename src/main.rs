use anyhow::anyhow;
use clap::Parser;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Reconstruct a file from multiple partially damaged copies.
#[derive(clap::Parser)]
#[command(version, author, about)]
struct Args {
    /// The path to the newly reconstructed file. If the file already exists, it is truncated.
    dest: PathBuf,

    /// The path of a damaged file from which the file will be reconstructed. All files have to be of the same
    /// length. To successfully reconstruct the file, for each byte there must be at least one damaged file with
    /// no damage to that byte.
    ///
    /// Damage ranges can be specified as `<offset>:<length>` or `<offset>:<length-left>:<length-right>`, where
    /// the damage range either starts at `offset` and contains `length` bytes or starts at `offset - length-left`
    /// and contains `length-left + length-right` bytes.
    ///
    /// Lengths may be omitted and a damage range simply specified as `<offset>` if a default length has been specified.
    #[arg(long, required = true, num_args = 1.., value_names = ["FILE", "DAMAGE_RANGE"])]
    damaged_file: Vec<Vec<OsString>>,

    /// The default length of a damage range if no length is explicitly specified.
    #[arg(long, conflicts_with_all = ["default_left_damage_len", "default_right_damage_len", "default_left_right_damage_len"])]
    default_damage_len: Option<u64>,

    /// The default length to the left of the offset of a damage range if no length is explicitly specified.
    #[arg(long, conflicts_with_all = ["default_damage_len", "default_left_right_damage_len"])]
    default_left_damage_len: Option<u64>,

    /// The default length to the right of the offset of a damage range if no length is explicitly specified.
    #[arg(long, conflicts_with_all = ["default_damage_len", "default_left_right_damage_len"])]
    default_right_damage_len: Option<u64>,

    /// The default length to both the left and the right of the offset of a damage range if no length is explicitly specified.
    #[arg(long, conflicts_with_all = ["default_damage_len", "default_left_damage_len", "default_right_damage_len"])]
    default_left_right_damage_len: Option<u64>,
}

fn main() {
    if let Err(why) = run(Args::parse()) {
        eprintln!("error: {}", why);
        std::process::exit(1);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct TwoSidedRange {
    offset: u64,
    len_left: u64,
    len_right: u64,
}

fn run(args: Args) -> Result<(), anyhow::Error> {
    let default_damage_len = if let Some(len) = args.default_damage_len {
        Some((0, len))
    } else if let Some(left_len) = args.default_left_damage_len {
        Some((left_len, args.default_right_damage_len.unwrap_or(0)))
    } else if let Some(right_len) = args.default_right_damage_len {
        Some((args.default_left_damage_len.unwrap_or(0), right_len))
    } else if let Some(len) = args.default_left_right_damage_len {
        Some((len, len))
    } else {
        None
    };

    let damaged_file_paths = parse_damaged_files(args.damaged_file, default_damage_len)?;
    assert!(damaged_file_paths.len() > 0);

    let mut file_lens = None;
    let mut damaged_files = Vec::with_capacity(damaged_file_paths.len());
    let mut damage_ranges = Vec::with_capacity(damaged_file_paths.len());

    for (path, ranges) in damaged_file_paths {
        let file = File::open(&path)?;
        let file_len = file.metadata()?.len();

        match file_lens {
            Some(file_lens) if file_lens != file_len => {
                return Err(anyhow!("`{}` has mismatched length", path.display()));
            }
            Some(_) => {}
            None => {
                file_lens = Some(file_len);
            }
        }

        let mut converted_ranges = Vec::with_capacity(ranges.len());
        for (idx, range) in ranges.iter().enumerate() {
            let start = range.offset.saturating_sub(range.len_left);
            let end = range.offset.saturating_add(range.len_right);

            if start >= file_len {
                return Err(anyhow!(
                    "{}: damage range [{start}, {end}) at index {idx} is out of bounds",
                    path.display()
                ));
            }

            let converted_range = std::cmp::min(start, file_len)..std::cmp::min(end, file_len);
            if converted_range.is_empty() {
                return Err(anyhow!("damage range is empty"));
            }

            converted_ranges.push(converted_range);
        }

        sort_and_merge_damage_ranges(file_len, &mut converted_ranges);

        damaged_files.push(file);
        damage_ranges.push(converted_ranges);
    }

    let plan = create_reconstruction_plan(file_lens.unwrap(), &mut damage_ranges)
        .map_err(|offset| anyhow!("cannot find undamaged data at offset {offset}"))?;

    reconstruct_file(&args.dest, &mut damaged_files, &plan)?;
    Ok(())
}

fn parse_damaged_files(
    damaged_files: Vec<Vec<OsString>>,
    default_damage_len: Option<(u64, u64)>,
) -> Result<Vec<(PathBuf, Vec<TwoSidedRange>)>, anyhow::Error> {
    let mut damaged_file_paths = Vec::with_capacity(damaged_files.capacity());
    for mut path_and_ranges in damaged_files {
        let (path, range_strs) = path_and_ranges.split_first_mut().unwrap();
        let mut ranges = Vec::with_capacity(range_strs.len());

        for range_str in range_strs {
            fn parse_number(bytes: &[u8], number_name: &str) -> Result<u64, anyhow::Error> {
                let number_str = str::from_utf8(bytes).map_err(|_| anyhow!("{number_name} is invalid UTF-8"))?;
                u64::from_str(number_str)
                    .map_err(|err| anyhow!("{number_name} is not an unsigned 64-bit integer: {}", err))
            }

            let (offset, len_left, len_right) = match range_str
                .as_encoded_bytes()
                .split(|b| *b == b':')
                .collect::<Vec<_>>()
                .as_slice()
            {
                &[] => return Err(anyhow!("missing damage range offset and length")),
                &[offset] => match default_damage_len {
                    Some((len_left, len_right)) => (parse_number(offset, "damage range offset")?, len_left, len_right),
                    None => return Err(anyhow!("missing damage range length")),
                },
                &[offset, len] => (
                    parse_number(offset, "damage range offset")?,
                    0,
                    parse_number(len, "damage range length")?,
                ),
                &[offset, len_left, len_right] => (
                    parse_number(offset, "damage range offset")?,
                    parse_number(len_left, "left damage range length")?,
                    parse_number(len_right, "right damage range length")?,
                ),
                &[_, _, _, ..] => return Err(anyhow!("cannot specify more than left and right damage range length")),
            };

            ranges.push(TwoSidedRange {
                offset,
                len_left,
                len_right,
            });
        }

        damaged_file_paths.push((PathBuf::from(std::mem::take(path)), ranges));
    }

    Ok(damaged_file_paths)
}

fn sort_and_merge_damage_ranges(file_len: u64, damage_ranges: &mut Vec<Range<u64>>) {
    damage_ranges.sort_unstable_by(|l, r| r.start.cmp(&l.start));

    let mut i = damage_ranges.len();
    while let (Some(range), last_range) = {
        let (next, prev) = damage_ranges.split_at_mut(i);
        (next.last_mut(), prev.first_mut())
    } {
        i -= 1;

        if range.start >= file_len {
            damage_ranges.drain(0..i + 1);
            break;
        }

        range.end = std::cmp::min(range.end, file_len);

        if range.is_empty() {
            damage_ranges.remove(i);
            continue;
        }

        if let Some(last_range) = last_range {
            if last_range.end >= range.start {
                last_range.end = std::cmp::max(last_range.end, range.end);
                damage_ranges.remove(i);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ReconstructionStep {
    file_idx: usize,
    range: Range<u64>,
}

fn create_reconstruction_plan(
    file_len: u64,
    damage_ranges: &mut [Vec<Range<u64>>],
) -> Result<Vec<ReconstructionStep>, u64> {
    let mut reconstruction_plan = Vec::new();

    let mut offset: u64 = 0;
    'search: while offset < file_len {
        for (i, damage_ranges) in damage_ranges.iter_mut().enumerate() {
            while damage_ranges.last().map_or(file_len, |r| r.end) <= offset {
                damage_ranges.pop();
            }

            let next_damage_range_start = damage_ranges.last().map_or(file_len, |r| r.start);
            if offset < next_damage_range_start {
                reconstruction_plan.push(ReconstructionStep {
                    file_idx: i,
                    range: offset..next_damage_range_start,
                });

                offset = next_damage_range_start;
                continue 'search;
            }
        }

        return Err(offset);
    }

    Ok(reconstruction_plan)
}

fn reconstruct_file(
    path: &Path,
    damaged_files: &mut [File],
    plan: &[ReconstructionStep],
) -> Result<(), std::io::Error> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }

    let mut file = BufWriter::new(File::create(path)?);

    for step in plan {
        let damaged_file = &mut damaged_files[step.file_idx];
        damaged_file.seek(SeekFrom::Start(step.range.start))?;
        let len = step.range.end - step.range.start;
        let bytes_read = std::io::copy(&mut damaged_file.take(len), &mut file)?;

        if bytes_read != len {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_damaged_files() {
        assert_eq!(
            parse_damaged_files(vec![vec![OsString::from("dir/file")]], None).unwrap(),
            vec![(PathBuf::from("dir/file"), vec![])]
        );

        assert_eq!(
            parse_damaged_files(vec![vec![OsString::from("dir/file"), OsString::from("12234:12")]], None).unwrap(),
            vec![(
                PathBuf::from("dir/file"),
                vec![TwoSidedRange {
                    offset: 12234,
                    len_left: 0,
                    len_right: 12
                }]
            )]
        );

        assert_eq!(
            parse_damaged_files(
                vec![
                    vec![
                        OsString::from("dir/file1"),
                        OsString::from("12234:12"),
                        OsString::from("23:2")
                    ],
                    vec![
                        OsString::from("dir/file2"),
                        OsString::from("12234:9:34"),
                        OsString::from("23:2:0")
                    ]
                ],
                None
            )
            .unwrap(),
            vec![
                (
                    PathBuf::from("dir/file1"),
                    vec![
                        TwoSidedRange {
                            offset: 12234,
                            len_left: 0,
                            len_right: 12
                        },
                        TwoSidedRange {
                            offset: 23,
                            len_left: 0,
                            len_right: 2
                        }
                    ]
                ),
                (
                    PathBuf::from("dir/file2"),
                    vec![
                        TwoSidedRange {
                            offset: 12234,
                            len_left: 9,
                            len_right: 34
                        },
                        TwoSidedRange {
                            offset: 23,
                            len_left: 2,
                            len_right: 0
                        }
                    ]
                )
            ]
        );

        assert!(parse_damaged_files(vec![vec![OsString::from("dir/file"), OsString::from("4561")]], None).is_err());
        assert!(parse_damaged_files(vec![vec![OsString::from("dir/file"), OsString::from("4561:abc")]], None).is_err());
        assert!(
            parse_damaged_files(
                vec![vec![OsString::from("dir/file"), OsString::from("4561:abc:def")]],
                None
            )
            .is_err()
        );
        assert!(parse_damaged_files(vec![vec![OsString::from("dir/file"), OsString::from("4561:-1")]], None).is_err());
        assert!(
            parse_damaged_files(
                vec![vec![
                    OsString::from("dir/file"),
                    OsString::from("4561:9999999999999999999999999999999999999")
                ]],
                None
            )
            .is_err()
        );

        assert_eq!(
            parse_damaged_files(vec![vec![OsString::from("dir/file")]], Some((0, 0))).unwrap(),
            vec![(PathBuf::from("dir/file"), vec![])]
        );

        assert_eq!(
            parse_damaged_files(
                vec![vec![OsString::from("dir/file"), OsString::from("12234:12")]],
                Some((0, 0))
            )
            .unwrap(),
            vec![(
                PathBuf::from("dir/file"),
                vec![TwoSidedRange {
                    offset: 12234,
                    len_left: 0,
                    len_right: 12
                }]
            )]
        );

        assert_eq!(
            parse_damaged_files(
                vec![
                    vec![
                        OsString::from("dir/file1"),
                        OsString::from("12234:12"),
                        OsString::from("23:2")
                    ],
                    vec![
                        OsString::from("dir/file2"),
                        OsString::from("12234:9:34"),
                        OsString::from("23:2:0")
                    ]
                ],
                Some((0, 0))
            )
            .unwrap(),
            vec![
                (
                    PathBuf::from("dir/file1"),
                    vec![
                        TwoSidedRange {
                            offset: 12234,
                            len_left: 0,
                            len_right: 12
                        },
                        TwoSidedRange {
                            offset: 23,
                            len_left: 0,
                            len_right: 2
                        }
                    ]
                ),
                (
                    PathBuf::from("dir/file2"),
                    vec![
                        TwoSidedRange {
                            offset: 12234,
                            len_left: 9,
                            len_right: 34
                        },
                        TwoSidedRange {
                            offset: 23,
                            len_left: 2,
                            len_right: 0
                        }
                    ]
                )
            ]
        );

        assert_eq!(
            parse_damaged_files(vec![vec![OsString::from("dir/file")]], Some((1024, 4096))).unwrap(),
            vec![(PathBuf::from("dir/file"), vec![])]
        );

        assert_eq!(
            parse_damaged_files(
                vec![vec![OsString::from("dir/file"), OsString::from("12234:12")]],
                Some((1024, 4096))
            )
            .unwrap(),
            vec![(
                PathBuf::from("dir/file"),
                vec![TwoSidedRange {
                    offset: 12234,
                    len_left: 0,
                    len_right: 12
                }]
            )]
        );

        assert_eq!(
            parse_damaged_files(
                vec![vec![OsString::from("dir/file"), OsString::from("12234")]],
                Some((1024, 4096))
            )
            .unwrap(),
            vec![(
                PathBuf::from("dir/file"),
                vec![TwoSidedRange {
                    offset: 12234,
                    len_left: 1024,
                    len_right: 4096
                }]
            )]
        );

        assert_eq!(
            parse_damaged_files(
                vec![
                    vec![
                        OsString::from("dir/file1"),
                        OsString::from("12234:12"),
                        OsString::from("23:2")
                    ],
                    vec![
                        OsString::from("dir/file2"),
                        OsString::from("12234:9:34"),
                        OsString::from("23:2:0")
                    ]
                ],
                Some((1024, 4096))
            )
            .unwrap(),
            vec![
                (
                    PathBuf::from("dir/file1"),
                    vec![
                        TwoSidedRange {
                            offset: 12234,
                            len_left: 0,
                            len_right: 12
                        },
                        TwoSidedRange {
                            offset: 23,
                            len_left: 0,
                            len_right: 2
                        }
                    ]
                ),
                (
                    PathBuf::from("dir/file2"),
                    vec![
                        TwoSidedRange {
                            offset: 12234,
                            len_left: 9,
                            len_right: 34
                        },
                        TwoSidedRange {
                            offset: 23,
                            len_left: 2,
                            len_right: 0
                        }
                    ]
                )
            ]
        );

        assert_eq!(
            parse_damaged_files(
                vec![
                    vec![
                        OsString::from("dir/file1"),
                        OsString::from("12234"),
                        OsString::from("23")
                    ],
                    vec![
                        OsString::from("dir/file2"),
                        OsString::from("12234"),
                        OsString::from("23")
                    ]
                ],
                Some((1024, 4096))
            )
            .unwrap(),
            vec![
                (
                    PathBuf::from("dir/file1"),
                    vec![
                        TwoSidedRange {
                            offset: 12234,
                            len_left: 1024,
                            len_right: 4096,
                        },
                        TwoSidedRange {
                            offset: 23,
                            len_left: 1024,
                            len_right: 4096,
                        }
                    ]
                ),
                (
                    PathBuf::from("dir/file2"),
                    vec![
                        TwoSidedRange {
                            offset: 12234,
                            len_left: 1024,
                            len_right: 4096,
                        },
                        TwoSidedRange {
                            offset: 23,
                            len_left: 1024,
                            len_right: 4096,
                        }
                    ]
                )
            ]
        );
    }

    #[test]
    fn test_sort_and_merge_damage_ranges() {
        let mut ranges = vec![];
        sort_and_merge_damage_ranges(4096, &mut ranges);
        assert_eq!(ranges, vec![]);

        let mut ranges = vec![0..50];
        sort_and_merge_damage_ranges(4096, &mut ranges);
        assert_eq!(ranges, vec![0..50]);

        let mut ranges = vec![0..5, 8..10];
        sort_and_merge_damage_ranges(4096, &mut ranges);
        assert_eq!(ranges, vec![8..10, 0..5]);

        let mut ranges = vec![0..9, 8..10, 100..150, 110..120];
        sort_and_merge_damage_ranges(4096, &mut ranges);
        assert_eq!(ranges, vec![100..150, 0..10]);

        let mut ranges = vec![110..120, 0..9, 8..10, 100..150];
        sort_and_merge_damage_ranges(4096, &mut ranges);
        assert_eq!(ranges, vec![100..150, 0..10]);

        let mut ranges = vec![0..5, 8..10, 200..200];
        sort_and_merge_damage_ranges(4096, &mut ranges);
        assert_eq!(ranges, vec![8..10, 0..5]);
    }

    #[test]
    fn test_create_reconstruction_plan() {
        let mut ranges = vec![vec![]];
        assert_eq!(
            create_reconstruction_plan(4096, &mut ranges),
            Ok(vec![ReconstructionStep {
                file_idx: 0,
                range: 0..4096
            }])
        );

        let mut ranges = vec![vec![], vec![]];
        assert_eq!(
            create_reconstruction_plan(4096, &mut ranges),
            Ok(vec![ReconstructionStep {
                file_idx: 0,
                range: 0..4096
            }])
        );

        let mut ranges = vec![vec![0..5], vec![]];
        assert_eq!(
            create_reconstruction_plan(4096, &mut ranges),
            Ok(vec![ReconstructionStep {
                file_idx: 1,
                range: 0..4096
            }])
        );

        let mut ranges = vec![vec![48..100], vec![]];
        assert_eq!(
            create_reconstruction_plan(4096, &mut ranges),
            Ok(vec![
                ReconstructionStep {
                    file_idx: 0,
                    range: 0..48
                },
                ReconstructionStep {
                    file_idx: 1,
                    range: 48..4096
                }
            ])
        );

        let mut ranges = vec![vec![48..100], vec![500..1000]];
        assert_eq!(
            create_reconstruction_plan(4096, &mut ranges),
            Ok(vec![
                ReconstructionStep {
                    file_idx: 0,
                    range: 0..48
                },
                ReconstructionStep {
                    file_idx: 1,
                    range: 48..500
                },
                ReconstructionStep {
                    file_idx: 0,
                    range: 500..4096
                }
            ])
        );

        let mut ranges = vec![vec![48..100], vec![500..1000], vec![]];
        assert_eq!(
            create_reconstruction_plan(4096, &mut ranges),
            Ok(vec![
                ReconstructionStep {
                    file_idx: 0,
                    range: 0..48
                },
                ReconstructionStep {
                    file_idx: 1,
                    range: 48..500
                },
                ReconstructionStep {
                    file_idx: 0,
                    range: 500..4096
                }
            ])
        );

        let mut ranges = vec![vec![0..100], vec![0..1000]];
        assert_eq!(create_reconstruction_plan(4096, &mut ranges), Err(0));

        let mut ranges = vec![vec![48..100], vec![60..1000]];
        assert_eq!(create_reconstruction_plan(4096, &mut ranges), Err(60));
    }
}
