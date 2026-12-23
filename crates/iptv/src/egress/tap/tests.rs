use super::*;

const VIDEO: u16 = 0x100;
const AAC: (u8, u16) = (0x0F, 0x101);

fn packet(pid: u16, key: bool, data: &[u8]) -> Vec<u8> {
    let stuffing = PACKET - 4 - data.len();
    let mut p = vec![0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x30];
    p.push(stuffing as u8 - 1);
    p.push(if key { 0x40 } else { 0 });
    p.resize(4 + stuffing, 0xFF);
    p.extend_from_slice(data);
    p
}

fn section(pid: u16, id: u8, body: &[u8]) -> Vec<u8> {
    let mut s = vec![0, id, 0xB0, (body.len() + 9) as u8, 0, 1, 0xC1, 0, 0];
    s.extend_from_slice(body);
    s.extend_from_slice(&[0; 4]);
    packet(pid, false, &s)
}

fn tables(sound: &[(u8, u16)]) -> Vec<u8> {
    let mut streams = vec![0xE1, 0, 0xF0, 0, 0x1B, 0xE1, 0, 0xF0, 0];
    for (kind, pid) in sound {
        streams.extend_from_slice(&[*kind, 0xE0 | (pid >> 8) as u8, *pid as u8, 0xF0, 0]);
    }
    [
        section(0, 0, &[0, 1, 0xF0, 0]),
        section(0x1000, 2, &streams),
    ]
    .concat()
}

fn pes(pid: u16, key: bool, ms: i64) -> Vec<u8> {
    let t = (ms * 90).rem_euclid(1 << 33);
    let mut d = vec![0, 0, 1, if pid == VIDEO { 0xE0 } else { 0xC0 }, 0, 0];
    d.extend_from_slice(&[0x80, 0x80, 5]);
    d.extend_from_slice(&[
        0x21 | (t >> 29) as u8 & 0x0E,
        (t >> 22) as u8,
        (t >> 14) as u8 | 1,
        (t >> 7) as u8,
        (t << 1) as u8 | 1,
    ]);
    d.extend_from_slice(&[0xAA; 20]);
    packet(pid, key, &d)
}

/// Picture and sound every 40 ms, a keyframe and the tables every two seconds.
/// `sound` says which track plays at a time.
fn feed(from: i64, to: i64, sound: impl Fn(i64) -> Option<(u8, u16)>) -> Vec<u8> {
    let mut out = Vec::new();
    for ms in (from..to).step_by(40) {
        if ms % 2000 == 0 {
            out.extend(tables(&sound(ms).into_iter().collect::<Vec<_>>()));
        }
        out.extend(pes(VIDEO, ms % 2000 == 0, ms));
        if let Some((_, pid)) = sound(ms) {
            out.extend(pes(pid, false, ms));
        }
    }
    out
}

/// The feed with AAC announced throughout but sent only when `sent` says.
fn dropping(from: i64, to: i64, sent: impl Fn(i64) -> bool) -> Vec<u8> {
    let mut now = from;
    let mut out = Vec::new();
    for p in feed(from, to, |_| Some(AAC)).chunks_exact(PACKET) {
        let pid = u16::from_be_bytes([p[1] & 31, p[2]]);
        if pid == VIDEO {
            now = decode_time(payload(p).unwrap()).unwrap() / 90;
        }
        if pid != AAC.1 || sent(now) {
            out.extend_from_slice(p);
        }
    }
    out
}

/// What ffmpeg got, and what the next one starts with, if there is a next.
fn play(scan: &mut Scan, bytes: &[u8], piece: usize) -> (Vec<u8>, Option<Vec<u8>>) {
    let mut out = Vec::new();
    let mut chunks = bytes.chunks(piece);
    while let Some(c) = chunks.next() {
        if let Some(mut rest) = scan.push(c, &mut out) {
            rest.extend(chunks.flatten());
            return (out, Some(rest));
        }
    }
    out.extend_from_slice(&scan.carry);
    (out, None)
}

fn playing(audio: Option<u16>) -> Scan {
    Scan {
        plays: Some(audio),
        ..Default::default()
    }
}

fn times(bytes: &[u8], pid: u16) -> Vec<i64> {
    bytes
        .chunks_exact(PACKET)
        .filter(|p| u16::from_be_bytes([p[1] & 31, p[2]]) == pid)
        .map(|p| decode_time(payload(p).unwrap()).unwrap() / 90)
        .collect()
}

#[test]
fn a_healthy_feed_passes_byte_for_byte_however_it_arrives() {
    let whole = feed(0, 20_000, |_| Some(AAC));
    // Joined in the middle of a packet, in pieces that fit nothing.
    for piece in [1, 187, 188, 1000, 65_536] {
        for from in [0, 188 * 7 + 50] {
            let (out, cut) = play(&mut playing(Some(AAC.1)), &whole[from..], piece);
            assert!(out == whole[from..] && cut.is_none(), "{piece} {from}");
        }
    }
    let text = b"#EXTM3U\nGGG\n";
    let (out, cut) = play(&mut playing(Some(AAC.1)), text, 3);
    assert!(out == text && cut.is_none());
}

#[test]
fn a_splice_a_wrap_and_a_short_silence_are_left_to_ffmpeg() {
    let sound = |_| Some(AAC);
    let splices = [
        feed(300_000, 308_000, sound),
        feed(20_000, 28_000, sound),
        feed(36_000, 44_000, sound),
    ]
    .concat();
    let wrap = (1i64 << 33) / 90 / 2000 * 2000;
    for bytes in [
        splices,
        feed(wrap - 6000, wrap + 6000, sound),
        dropping(0, 20_000, |ms| !(9000..9900).contains(&ms)),
        dropping(0, 20_000, |ms| ms < 9000),
    ] {
        let (out, cut) = play(&mut playing(Some(AAC.1)), &bytes, 1000);
        assert!(out == bytes && cut.is_none());
    }
}

#[test]
fn sound_that_comes_back_starts_the_next_ffmpeg_at_a_keyframe_with_no_picture_lost() {
    let bytes = dropping(0, 40_000, |ms| !(9000..17_400).contains(&ms));
    let mut scan = playing(Some(AAC.1));
    let (out, rest) = play(&mut scan, &bytes, 1000);
    let rest = rest.expect("a new ffmpeg");
    let pictures = [times(&out, VIDEO), times(&rest, VIDEO)].concat();
    assert_eq!(pictures, (0..40_000).step_by(40).collect::<Vec<_>>());
    assert_eq!(times(&rest, VIDEO)[0], 18_000);
    assert!(rest.starts_with(&tables(&[AAC])), "it can start at once");
    // The old one, whose clock would misplace it, is not given the sound.
    assert_eq!(times(&out, AAC.1).last(), Some(&8960));
    assert_eq!(times(&rest, AAC.1)[0], 18_000);

    // A track ffmpeg does not play may come and go.
    let (_, cut) = play(&mut playing(Some(0x777)), &bytes, 1000);
    assert!(cut.is_none());

    // Nor is a feed that keeps dropping its sound cut again at once.
    scan.restart();
    scan.plays = Some(Some(AAC.1));
    let (_, cut) = play(&mut scan, &bytes, 1000);
    assert!(cut.is_none());
    scan.past.cut_at = Instant::now().checked_sub(CUT_EVERY);
    let (_, cut) = play(&mut scan, &pes(VIDEO, true, 40_000), 1000);
    assert!(cut.is_some(), "but it is not forgotten");
}

#[test]
fn sound_that_arrives_after_ffmpeg_gave_up_on_it_gets_an_ffmpeg_once() {
    const LATER: (u8, u16) = (0x81, 0x101);
    let late = feed(0, 30_000, |ms| (ms >= 20_000).then_some(AAC));
    let missing = dropping(0, 30_000, |ms| ms >= 20_000);
    for bytes in [&late, &missing] {
        let mut scan = playing(None);
        let (out, rest) = play(&mut scan, bytes, 1000);
        let rest = rest.expect("a new ffmpeg");
        // What it takes to be sure of the track, and no more.
        assert_eq!(times(&out, AAC.1).len(), SOUNDING as usize - 1);
        assert_eq!(times(&rest, AAC.1)[0], 22_000);
        assert_eq!(times(&out, VIDEO).len() + times(&rest, VIDEO).len(), 750);
        // It could not play the track either: that is the end of it, until
        // the track becomes another.
        scan.restart();
        scan.plays = Some(None);
        scan.past.cut_at = None;
        assert!(play(&mut scan, &rest, 1000).1.is_none());
        let other = feed(30_000, 40_000, |_| Some(LATER));
        assert!(play(&mut scan, &other, 1000).1.is_some());
    }
    // A feed with no sound, or with sound nobody can play, is left alone.
    let mut locked = late;
    for p in locked.chunks_exact_mut(PACKET) {
        if u16::from_be_bytes([p[1] & 31, p[2]]) == AAC.1 {
            p[3] |= 0x80;
        }
    }
    for bytes in [feed(0, 30_000, |_| None), locked] {
        let (out, cut) = play(&mut playing(None), &bytes, 1000);
        assert!(out == bytes && cut.is_none());
    }
}

#[test]
fn sound_that_changes_codec_or_pid_gets_a_new_ffmpeg() {
    let to = |next| {
        feed(0, 30_000, move |ms| {
            Some(if ms < 9000 { AAC } else { next })
        })
    };
    // Announced at 10 s, so cut at the keyframe after: 12 s.
    for next in [(0x81, 0x101), (0x03, 0x101), (0x0F, 0x12C)] {
        let (_, rest) = play(&mut playing(Some(AAC.1)), &to(next), 1000);
        let rest = rest.expect("a new ffmpeg");
        assert_eq!(times(&rest, VIDEO)[0], 12_000);
        assert_eq!(times(&rest, next.1)[0], 12_000);
    }
    let ac3 = feed(0, 30_000, |ms| {
        Some((if ms < 9000 { 0x81 } else { 0x87 }, 0x101))
    });
    assert!(play(&mut playing(Some(0x101)), &ac3, 1000).1.is_none());
}

/// Until FFmpeg's log has said what it plays, or if it never does, every feed
/// passes as it came and the running ffmpeg is kept.
#[test]
fn no_feed_is_touched_when_what_ffmpeg_plays_is_unknown() {
    for bytes in [
        dropping(0, 40_000, |ms| !(9000..17_400).contains(&ms)),
        dropping(0, 30_000, |ms| ms >= 20_000),
        feed(0, 30_000, |ms| (ms >= 20_000).then_some(AAC)),
        feed(0, 30_000, |ms| {
            Some(if ms < 9000 { AAC } else { (0x81, 0x101) })
        }),
        feed(0, 30_000, |ms| {
            Some(if ms < 9000 { AAC } else { (0x0F, 0x12C) })
        }),
    ] {
        let (out, cut) = play(&mut Scan::default(), &bytes, 1000);
        assert!(out == bytes && cut.is_none());
    }
}

#[test]
fn a_damaged_programme_table_is_passed_on_and_not_believed() {
    for len in 0..=255 {
        let mut bytes = feed(0, 4000, |_| Some(AAC));
        // The table's own length, in the second packet.
        let at = PACKET * 2
            - (tables(&[AAC])[PACKET..].iter().rev())
                .position(|b| *b == 0xFF)
                .unwrap();
        bytes[at + 3] = len;
        let (out, _) = play(&mut playing(Some(AAC.1)), &bytes, 1000);
        assert!(out == bytes, "{len}");
    }
}

#[test]
fn chunked_framing_comes_off_whatever_the_pieces() {
    let body = b"4\r\nWiki\r\nb;x=y\r\npedia in\r\nc\r\n0\r\n\r\n";
    for piece in 1..body.len() {
        let mut f = Unframe::of(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        let mut out = Vec::new();
        for c in body.chunks(piece) {
            f.push(c, &mut out);
        }
        assert_eq!(out, b"Wikipedia in\r\nc");
        assert!(f.ended);
    }
    for head in [
        "HTTP/1.1 302 Found\r\nLocation: http://x/\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
    ] {
        assert!(Unframe::of(head.as_bytes()).is_none(), "{head}");
    }
}
