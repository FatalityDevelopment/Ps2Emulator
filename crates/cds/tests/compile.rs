//! CDS compiled against what Code Designer's own compiler makes of the same
//! scripts (the expected codes and diagnostics are its output).

use ps2_cds::{Access, Options, Severity, Sidecar, compile};

/// Every directive, block and instruction form, as Code Designer compiles
/// it.
const FEATURE_CODES: [(u32, u32); 40] = [
    (0x20100000, 0x24080005),
    (0x20100004, 0x3C091234),
    (0x20100008, 0x35295678),
    (0x2010000C, 0x3C040010),
    (0x20100010, 0x3484007C),
    (0x20100014, 0x3C02DEAD),
    (0x20100018, 0x3442BEEF),
    (0x2010001C, 0x8C990010),
    (0x20100020, 0x27390003),
    (0x20100024, 0xAC990010),
    (0x20100028, 0x24191234),
    (0x2010002C, 0xA4990002),
    (0x20100030, 0x808A0004),
    (0x20100034, 0xAC8A0008),
    (0x20100038, 0x3C180040),
    (0x2010003C, 0x37180000),
    (0x20100040, 0x8F180000),
    (0x20100044, 0x8F180010),
    (0x20100048, 0x3C190000),
    (0x2010004C, 0x37390005),
    (0x20100050, 0xAF190020),
    (0x20100054, 0x0109082A),
    (0x20100058, 0x1420FFE9),
    (0x2010005C, 0x00000000),
    (0x20100060, 0x1100FFE7),
    (0x20100064, 0x00000000),
    (0x20100068, 0x0C040000),
    (0x2010006C, 0x00000000),
    (0x20100070, 0x3C0B0010),
    (0x20100074, 0x256B007C),
    (0x20100078, 0x01020304),
    (0x2010007C, 0x00216948),
    (0x20100080, 0x1000FFFF),
    (0x20100084, 0x00000000),
    (0x10200000, 0x00001234),
    (0xE0020001, 0x00300000),
    (0xE0010000, 0x00300002),
    (0x20300004, 0x00000002),
    (0xB0000001, 0x0000003C),
    (0x00300008, 0x0000007F),
];

#[test]
fn features_compile_as_code_designer_compiles_them() {
    let out = compile(include_str!("scripts/features.cds"), &Options::default());
    let codes: Vec<(u32, u32)> = out.codes.iter().map(|c| (c.code, c.value)).collect();
    assert_eq!(codes, FEATURE_CODES);
    // Words are the assembled ones only: no raw, freeze, cond or timer codes.
    assert_eq!(out.words.len(), 34);
    assert!(out.words.iter().all(|&(a, _)| (0x0010_0000..0x0010_0088).contains(&a)));
    assert!(!out.has_errors());
    assert_eq!(
        out.sidecars,
        [
            Sidecar::Assert { address: 0x0010_0000, equal: true, value: 0, line: 35 },
            Sidecar::Breakpoint { address: 0x0010_0088, line: 36 },
            Sidecar::Watchpoint {
                address: 0x0030_0000,
                size: 2,
                access: Access::ReadWrite,
                line: 37
            },
            Sidecar::Log { message: "done".into(), line: 38 },
        ]
    );
}

/// Line, column, code and severity of each diagnostic Code Designer gives.
const DIAGNOSTICS: [(usize, usize, Option<&str>, Severity); 24] = [
    (1, 9, Some("CDS0015"), Severity::Warning),
    (3, 9, Some("CDS0014"), Severity::Error),
    (4, 9, Some("CDS0014"), Severity::Error),
    (5, 8, Some("CDS0013"), Severity::Error),
    (6, 8, Some("CDS0014"), Severity::Error),
    (7, 8, Some("CDS0012"), Severity::Error),
    (8, 13, Some("CDS0001"), Severity::Warning),
    (8, 1, Some("CDS0002"), Severity::Error),
    (9, 5, Some("CDS0014"), Severity::Error),
    (10, 1, Some("CDS0010"), Severity::Error),
    (11, 1, Some("CDS0008"), Severity::Error),
    (12, 25, Some("CDS0016"), Severity::Warning),
    (13, 1, Some("CDS0017"), Severity::Error),
    (14, 1, Some("CDS0012"), Severity::Warning),
    (16, 1, None, Severity::Error),
    (17, 1, None, Severity::Error),
    (18, 1, Some("CDS0021"), Severity::Error),
    (22, 1, Some("CDS0002"), Severity::Error),
    (23, 1, Some("CDS0002"), Severity::Error),
    (28, 9, Some("CDS0001"), Severity::Error),
    (34, 15, Some("CDS0014"), Severity::Error),
    (36, 1, Some("CDS0004"), Severity::Error),
    (24, 1, Some("CDS0006"), Severity::Warning),
    (26, 1, Some("CDS0007"), Severity::Warning),
];

#[test]
fn diagnostics_fire_where_code_designer_places_them() {
    let out = compile(include_str!("scripts/diags.cds"), &Options::default());
    let mut found: Vec<_> =
        out.diagnostics.iter().map(|d| (d.line, d.column, d.code.as_deref(), d.severity)).collect();
    let mut expected = DIAGNOSTICS.to_vec();
    found.sort_by_key(|d| (d.0, d.1, d.2));
    expected.sort_by_key(|d| (d.0, d.1, d.2));
    assert_eq!(found, expected);
    let message = |line| &out.diagnostics.iter().find(|d| d.line == line).unwrap().message;
    assert_eq!(message(7), "unresolved label reference ':missing' in 'la t0, :missing'");
    assert_eq!(
        message(18),
        "label 'dup' is defined more than once (references resolve to the last definition at $00100020)"
    );
}

#[test]
fn external_labels_resolve_unless_the_script_defines_them() {
    let options = Options {
        labels: [("Player".to_owned(), 0x0040_853C), ("here".to_owned(), 0x0090_0000)].into(),
        ..Options::default()
    };
    let out = compile(
        "address $00100000
la a0, :player
here:
j :here
nop",
        &options,
    );
    let words: Vec<u32> = out.words.iter().map(|w| w.1).collect();
    assert_eq!(words, [0x3C04_0040, 0x3484_853C, 0x0804_0002, 0]);
}

#[test]
fn includes_read_through_the_reader() {
    let read = |p: &std::path::Path| {
        p.ends_with("lib.cds").then(|| {
            "address $00100000
fn_a:
jr ra
nop"
            .to_owned()
        })
    };
    let out = ps2_cds::compile_with(
        "include \"lib.cds\"
address $00100100
jal :fn_a
nop",
        &Options::default(),
        &read,
    );
    assert!(!out.has_errors(), "{:?}", out.diagnostics);
    assert_eq!(out.words.iter().map(|w| w.1).collect::<Vec<_>>(), [0x03E0_0008, 0, 0x0C04_0000, 0]);
}

/// The guide's preprocessor examples: constants, aliases, macros, compile
/// and run-time `if`, `repeat`, `while` and functions.
const PREPROCESSED_WORDS: [u32; 32] = [
    0x03E0_0008,
    0,
    0x2402_270F,
    0x0085_1020,
    0x0046_1020,
    0x3C04_0012,
    0x3484_3456,
    0x3C19_0000,
    0x3739_0005,
    0x1519_0002,
    0,
    0,
    0x2419_0004,
    0,
    0x2739_FFFF,
    0x1720_FFFD,
    0,
    0x1100_0004,
    0,
    0x2508_FFFF,
    0x0804_0011,
    0,
    0x0100_2021,
    0x0120_2821,
    0x0C04_0000,
    0,
    0x0084_1021,
    0x03E0_0008,
    0,
    0x0100_2021,
    0x0C04_001A,
    0,
];

#[test]
fn the_preprocessor_expands_as_code_designer_does() {
    let out = compile(include_str!("scripts/preprocess.cds"), &Options::default());
    assert_eq!(out.words.iter().map(|w| w.1).collect::<Vec<_>>(), PREPROCESSED_WORDS);
    assert_eq!(out.sidecars, [Sidecar::Log { message: "debug build".into(), line: 25 }]);
    let codes: Vec<_> = out.diagnostics.iter().map(|d| (d.line, d.code.as_deref())).collect();
    assert_eq!(codes, [(29, Some("CDS1007")), (32, Some("CDS1004"))]);
}

#[test]
fn lines_are_the_source_lines_not_the_expanded_ones() {
    let source = "macro bad(r)\n  addiu r, r\nendmacro\nconst X 1\n\nif X\n  nop\n  bogus t0\nendif\nbad($t0)\n";
    let out = compile(source, &Options::default());
    let lines: Vec<_> = out.diagnostics.iter().map(|d| (d.line, d.code.as_deref())).collect();
    // `bogus` is on line 8 inside the `if`; the macro's error is at its call.
    assert_eq!(lines, [(8, Some("CDS0002")), (10, Some("CDS0002"))]);
    assert_eq!(out.codes.iter().map(|c| c.line).collect::<Vec<_>>(), [7, 8, 10]);
}

#[test]
fn columns_count_from_the_line_as_written() {
    let out = compile("address $00100000\n    li q9, 1\n\tla a0, :nowhere\n", &Options::default());
    let places: Vec<_> = out.diagnostics.iter().map(|d| (d.line, d.column)).collect();
    assert_eq!(places, [(2, 8), (3, 9)]);
}

#[test]
fn label_folders_give_the_ee_sets_names_only() {
    let dir = std::env::temp_dir().join(format!("cds-labels-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let set = |name: &str, space: Option<&str>, label: &str, address: &str| {
        let space = space.map_or(String::new(), |s| format!(r#""space": "{s}","#));
        format!(
            r#"{{"setName": "{name}", {space} "entries": [{{"address": "{address}", "name": "{label}"}}, {{"address": "{address}:+0x0004", "name": "member"}}]}}"#
        )
    };
    let files = [
        ("player.json", set("player", None, "Player", "0x0040853C")),
        ("ee.json", set("ee", Some("ee"), "Weapons", "0x004B8A54")),
        ("IOP_ intrman.json", set("IOP: intrman", None, "imp_CpuSuspendIntr", "0x00006338")),
        ("iop.json", set("iop", Some("iop-ram"), "sceCdRead", "0x0002D000")),
    ];
    for (file, text) in &files {
        std::fs::write(dir.join(file), text).unwrap();
    }
    let labels = ps2_cds::load_labels(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    let mut names: Vec<_> = labels.into_iter().collect();
    names.sort();
    assert_eq!(names, [("player".to_owned(), 0x0040_853C), ("weapons".to_owned(), 0x004B_8A54)]);
}
