use super::*;
use crate::dvr::tests::ts_packet;

fn piece(first: f64, secs: f64, segment: usize) -> Piece {
    Piece {
        path: PathBuf::from("/none"),
        offset: 0,
        len: 0,
        first,
        secs,
        segment,
        segments: segments_of(secs),
    }
}

#[test]
fn a_part_is_cut_into_whole_segments_and_a_worthwhile_rest() {
    for (secs, n) in [(0.2, 1), (6.0, 1), (6.9, 1), (7.0, 2), (12.5, 2), (18.0, 3)] {
        assert_eq!(segments_of(secs), n, "{secs}");
    }
}

#[test]
fn the_playlist_lists_everything_and_marks_where_a_part_begins() {
    let list = playlist(&[piece(0.0, 13.0, 0), piece(0.0, 6.2, 3)], "t=a.b&v=1");
    assert!(list.starts_with("#EXTM3U\n") && list.ends_with("#EXT-X-ENDLIST\n"));
    assert!(list.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
    let body: Vec<&str> = list.lines().skip(5).collect();
    assert_eq!(
        body[..8],
        [
            "#EXTINF:6.000,",
            "0.ts?t=a.b&v=1",
            "#EXTINF:6.000,",
            "1.ts?t=a.b&v=1",
            "#EXTINF:1.000,",
            "2.ts?t=a.b&v=1",
            "#EXT-X-DISCONTINUITY",
            "#EXTINF:6.000,",
        ]
    );
}

#[test]
fn a_seek_starts_before_the_place_it_wants_across_the_clocks_wrap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("part-0001.ts");
    // A picture a second for five minutes, a window's worth of bytes each, from
    // 100 s before the clock wraps.
    let first = WRAP as u64 - 100;
    let filler = vec![0u8; (LOOK / 2 - TS_PACKET) as usize];
    let mut bytes = Vec::new();
    for s in 0..300 {
        bytes.extend(ts_packet((first + s) % WRAP as u64));
        bytes.extend(&filler);
    }
    std::fs::write(&path, &bytes).unwrap();
    let pieces = timeline(vec![(path, 0, bytes.len() as u64)]);
    let p = &pieces[0];
    // The clock wraps a fraction past a whole second.
    assert!((p.secs - 299.0).abs() < 1.0, "{}", p.secs);
    assert_eq!(seek(p, 0.0), (0, p.first));
    for want in [6.0, 60.0, 180.0, 294.0] {
        let (at, pts) = seek(p, want);
        let secs = since(p.first, pts);
        assert!(
            secs <= want - LEAD && secs >= want - LEAD - 3.0,
            "{want}: {secs}"
        );
        assert_eq!(at % LOOK, 0);
    }
}

#[test]
fn a_cut_ends_with_its_last_segment() {
    let p = piece(1000.0, 12.5, 4);
    let cut = Cut::new(&p, 1, 1002.0);
    assert_eq!((cut.from, cut.at, cut.number), (1006.0, 6.0, 5));
    // The half second past the last whole segment is left out.
    assert!(cut.secs < 6.0 && cut.secs > 5.9);
    assert!(!cut.below_zero && Cut::new(&p, 0, WRAP - 3.0).below_zero);
}
