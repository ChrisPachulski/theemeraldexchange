#!/bin/bash
# Synthesize the softtuner's test broadcasts with the system ffmpeg (6.1).
#
#   crates/softtuner/scripts/make-broadcasts.sh <outdir>
#
# EVERYTHING THIS WRITES IS MADE UP. The pictures are test patterns, the sound
# is test tones, the captions are counters. They exist to find bugs in antenna
# TV playback (interlacing, 5.1 audio, captions, loss, loop seams); they are
# never a quality score and never stand in for a real station. Do not commit
# the output.
#
# Four transport streams, one program each, shaped like ATSC 1.0 services:
#   ch5.1-1080i-mpeg2.ts  1920x1080 interlaced 29.97 (top field first) MPEG-2,
#                         AC-3 5.1 384k, GOP 15, 18 Mb/s constant-rate mux
#   ch7.1-720p-mpeg2.ts   1280x720 progressive 59.94 MPEG-2, AC-3 5.1 384k
#   ch9.2-480i-mpeg2.ts   704x480 interlaced 29.97 (4:3) MPEG-2, AC-3 stereo 192k
#   ch11.1-1080i-h264.ts  1920x1080 interlaced 29.97 H.264, AC-3 5.1 384k
#
# The interlaced ones are true interlace: a 59.94 fps source whose whole
# picture scrolls sideways every field is woven into 29.97 frames, so the two
# fields of a frame are 1/59.94 s apart, and it is encoded field-aware.
#
# Burned in, so loss and the loop seam can be seen and measured:
#   top line     channel label + frame number + timecode, drawn on whole frames
#   second line  field number (interlaced) drawn on the 59.94 source: each
#                field shows its own number, so a weave shows two numbers combed
#
# Sound: one steady tone per speaker (FL FR FC LFE BL BR), a different set on
# every channel, so a swapped or dropped speaker is audible and measurable.
#
# Captions: CEA-608 (CC1, roll-up) as ATSC A/53 picture user data, one numbered
# line every 64 frames. ffmpeg 6.1 cannot originate A/53 captions on its own
# (encoders only pass through what a decoder found in an input), so this
# script writes the user data into the MPEG-2 pictures itself with python3
# (required), and the H.264 channel inherits them through ffmpeg's MPEG-2
# decoder -> libx264 `-a53cc`.
#
# Length: FRAMES 29.97 fps frames (default 1920 = 64.064 s, not 60 s exactly:
# 1920 frames is the shortest run near a minute that is also a whole number of
# AC-3 frames (2002), so picture and sound both loop without a gap or overlap).
# FRAMES=1800 gives 60.06 s with a sound seam a few milliseconds off.
#
# SUBCHANNELS=1 also writes two small subchannels, 704x480 interlaced with
# 64 kb/s stereo sound packed a third of a second to the packet, as stations
# with many subchannels send it:
#   ch5.2-480i-lowaudio.ts  ch7.2-480i-lowaudio.ts
set -euo pipefail

OUT=${1:?usage: make-broadcasts.sh <outdir>}
FRAMES=${FRAMES:-1920}
THREADS=${THREADS:-2}
mkdir -p "$OUT"
TMP=$(mktemp -d "$OUT/.work.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

FF=(ffmpeg -hide_banner -loglevel warning -nostdin -y -threads "$THREADS")
# Newer ffmpegs dropped -top; setfield in the filter chain says the same.
TOP=""
HELP=$("${FF[@]}" -h full 2>/dev/null)
case $HELP in *$'\n-top '*) TOP="-top 1" ;; esac
FONT=$(fc-match -f '%{file}' monospace 2>/dev/null || true)
FONTARG=""
if [ -n "$FONT" ] && [ -f "$FONT" ]; then FONTARG="fontfile=$FONT:"; fi

# AC-3 frames that last exactly as long as the picture (1536 samples each at 48 kHz).
AFRAMES=$(( FRAMES * 1001 * 48000 / 30000 / 1536 ))
if [ "$AFRAMES" -lt 1 ] || [ $(( FRAMES % 2 )) -ne 0 ]; then
  echo "make-broadcasts: FRAMES must be an even number of frames" >&2
  exit 2
fi
SECS=$(awk "BEGIN { printf \"%.6f\", $FRAMES * 1001 / 30000 }")

if ! command -v python3 >/dev/null 2>&1; then
  echo "make-broadcasts: python3 is needed (it writes the caption user data ffmpeg cannot)" >&2
  exit 2
fi

# video <name> <label> <size> <progressive|interlaced> <scroll-per-source-frame> <encoder args...>
# Writes $TMP/<name>.m2v: an MPEG-2 elementary stream.
video() {
  local name=$1 label=$2 size=$3 scan=$4 scroll=$5; shift 5
  local big=48 y2=130
  if [ "${size%x*}" -lt 1000 ]; then big=22; y2=62; fi
  local text="drawtext=${FONTARG}fontsize=$big:fontcolor=white:box=1:boxcolor=black@0.85:boxborderw=8"
  local chain="testsrc2=size=$size:rate=60000/1001,scroll=horizontal=$scroll"
  if [ "$scan" = interlaced ]; then
    chain="$chain,$text:x=40:y=$y2:text='field %{eif\\:n\\:d\\:6}'"
    chain="$chain,tinterlace=mode=interleave_top,setfield=tff"
    chain="$chain,$text:x=40:y=40:text='MADE-UP TEST $label  frame %{eif\\:n\\:d\\:5}  %{pts\\:hms}'"
    "${FF[@]}" -f lavfi -i "$chain" -frames:v "$FRAMES" -pix_fmt yuv420p \
      -c:v mpeg2video -flags +ilme+ildct $TOP -bf 2 "$@" -f mpeg2video "$TMP/$name.m2v"
  else
    chain="$chain,$text:x=40:y=40:text='MADE-UP TEST $label  frame %{eif\\:n\\:d\\:5}  %{pts\\:hms}'"
    "${FF[@]}" -f lavfi -i "$chain" -frames:v $(( FRAMES * 2 )) -pix_fmt yuv420p \
      -c:v mpeg2video -bf 2 "$@" -f mpeg2video "$TMP/$name.m2v"
  fi
}

# captions <name> <label> <frames-per-608-pair>
# Rewrites $TMP/<name>.m2v with A/53 caption user data in every picture, then
# appends a copy of its first GOP. The copy is never muxed: ffmpeg cannot
# timestamp the last reordered pictures of a bare elementary stream, so it
# needs something after them to read ahead into, and the mux stops before it.
captions() {
  python3 - "$TMP/$1.m2v" "$2" "$3" <<'PY'
import sys

path, label, per_pair = sys.argv[1], sys.argv[2], int(sys.argv[3])
data = open(path, "rb").read()

def parity(b):
    return b | 0x80 if bin(b).count("1") % 2 == 0 else b

def pair(a, b):
    return bytes([parity(a), parity(b)])

RU2, CR, PAC15 = (0x14, 0x25), (0x14, 0x2D), (0x14, 0x60)
NULL = pair(0x00, 0x00)
CYCLE = 64  # caption slots (29.97 per second) between lines

def slot_pair(slot):
    """The CC1 byte pair of caption slot `slot`: a roll-up line every CYCLE slots."""
    number, pos = divmod(slot, CYCLE)
    text = ("SOFTTUNER %s CAPTION %03d" % (label, number % 1000))[:32]
    if len(text) % 2:
        text += " "
    seq = [RU2, RU2, CR, CR, PAC15, PAC15]
    seq += [(ord(text[i]), ord(text[i + 1])) for i in range(0, len(text), 2)]
    return pair(*seq[pos]) if pos < len(seq) else NULL

def user_data(display):
    """ATSC A/53 cc_data for the picture shown `display`-th."""
    if per_pair == 1:
        # One frame = two fields: field 1 carries CC1, field 2 is idle.
        triples = [(0xFC, slot_pair(display)), (0xFD, NULL)]
    elif display % per_pair == 0:
        triples = [(0xFC, slot_pair(display // per_pair))]
    else:
        triples = [(0xFD, NULL)]
    body = b"GA94\x03" + bytes([0x40 | len(triples)]) + b"\xff"
    for kind, two in triples:
        body += bytes([kind]) + two
    return b"\x00\x00\x01\xb2" + body + b"\xff"

out = bytearray()
pos = 0
gop_base = 0      # pictures before the current GOP
pictures = 0
pending = None    # display index of the picture whose first slice is still ahead
while True:
    at = data.find(b"\x00\x00\x01", pos)
    if at < 0 or at + 6 > len(data):
        break
    code = data[at + 3]
    if code == 0xB8:
        gop_base = pictures
    elif code == 0x00:
        temporal = (data[at + 4] << 2) | (data[at + 5] >> 6)
        pending = gop_base + temporal
        pictures += 1
    elif code == 0x01 and pending is not None:
        out += data[pos:at]
        out += user_data(pending)
        pos = at
        pending = None
    at += 3
    out += data[pos:at]
    pos = at
out += data[pos:]
second_gop = out.find(b"\x00\x00\x01\xb3", 4)
out += out[:second_gop if second_gop > 0 else len(out)]
open(path, "wb").write(out)
sys.stderr.write("captions: %s: %d pictures\n" % (path, pictures))
PY
}

# tones <layout> <base Hz>: one tone per speaker.
tones() {
  local layout=$1 base=$2
  if [ "$layout" = stereo ]; then
    echo "sine=f=$base:r=48000:d=$SECS[a0];sine=f=$(( base * 3 / 2 )):r=48000:d=$SECS[a1];[a0][a1]join=inputs=2:channel_layout=stereo,volume=0.25[a]"
  else
    echo "sine=f=$base:r=48000:d=$SECS[a0];sine=f=$(( base * 5 / 4 )):r=48000:d=$SECS[a1];sine=f=$(( base * 3 / 2 )):r=48000:d=$SECS[a2];sine=f=60:r=48000:d=$SECS[a3];sine=f=$(( base * 2 )):r=48000:d=$SECS[a4];sine=f=$(( base * 5 / 2 )):r=48000:d=$SECS[a5];[a0][a1][a2][a3][a4][a5]join=inputs=6:channel_layout=5.1,volume=0.25[a]"
  fi
}

# More options for mux (words, no spaces inside one).
MUXARGS=""

# mux <name> <out.ts> <fps> <frames> <layout> <base Hz> <audio kb/s> <mux b/s> <service name> [video encoder args...]
# Without encoder args the MPEG-2 pictures are copied; with them they are re-encoded.
mux() {
  local name=$1 out=$2 fps=$3 frames=$4 layout=$5 base=$6 abr=$7 rate=$8 service=$9; shift 9
  local vcodec=(-c:v copy)
  if [ $# -gt 0 ]; then vcodec=("$@"); fi
  # Sound first, cut to exactly AFRAMES whole AC-3 frames (abr*4 bytes each).
  "${FF[@]}" -filter_complex "$(tones "$layout" "$base")" -map '[a]' \
    -c:a ac3 -b:a "${abr}k" -f ac3 "$TMP/$name.full.ac3"
  head -c $(( AFRAMES * abr * 4 )) "$TMP/$name.full.ac3" > "$TMP/$name.ac3"
  "${FF[@]}" -fflags +genpts -f mpegvideo -framerate "$fps" -i "$TMP/$name.m2v" \
    -f ac3 -i "$TMP/$name.ac3" -map 0:v -map 1:a \
    "${vcodec[@]}" -frames:v "$frames" -c:a copy \
    -metadata service_name="$service" -metadata service_provider="softtuner made-up test" \
    $MUXARGS -f mpegts -muxrate "$rate" -pcr_period 30 -pat_period 0.1 -sdt_period 1 "$OUT/$out"
  echo "wrote $OUT/$out"
}

echo "make-broadcasts: $FRAMES frames ($SECS s) per channel, $AFRAMES AC-3 frames, into $OUT"

# (a) 5.1: 1080i29.97 MPEG-2, 15 Mb/s video in an 18 Mb/s mux, GOP 15.
video ch5.1 "5.1 1080i MPEG-2" 1920x1080 interlaced 0.0125 \
  -g 15 -b:v 15M -minrate 15M -maxrate 15M -bufsize 9781248
captions ch5.1 "CH 5.1" 1
mux ch5.1 ch5.1-1080i-mpeg2.ts 30000/1001 "$FRAMES" 5.1 300 384 18000000 "TEST 5.1"

# (b) 7.1: 720p59.94 MPEG-2, 11 Mb/s video in a 13 Mb/s mux, GOP 30.
video ch7.1 "7.1 720p MPEG-2" 1280x720 progressive 0.0125 \
  -g 30 -b:v 11M -minrate 11M -maxrate 11M -bufsize 9781248
captions ch7.1 "CH 7.1" 2
mux ch7.1 ch7.1-720p-mpeg2.ts 60000/1001 $(( FRAMES * 2 )) 5.1 340 384 13000000 "TEST 7.1"

# (c) 9.2: 480i29.97 4:3 MPEG-2, 3.5 Mb/s video in a 4.5 Mb/s mux, stereo.
video ch9.2 "9.2 480i MPEG-2" 704x480 interlaced 0.0114 \
  -g 15 -b:v 3500k -minrate 3500k -maxrate 3500k -bufsize 1835008 -aspect 4:3
captions ch9.2 "CH 9.2" 1
mux ch9.2 ch9.2-480i-mpeg2.ts 30000/1001 "$FRAMES" stereo 380 192 4500000 "TEST 9.2"

# (d) 11.1: 1080i29.97 H.264. Made as near-lossless MPEG-2 first so it gets
# captions the same way, then encoded field-aware with libx264.
video ch11.1 "11.1 1080i H.264" 1920x1080 interlaced 0.0125 \
  -g 15 -q:v 2 -maxrate 60M -bufsize 20M
captions ch11.1 "CH 11.1" 1
mux ch11.1 ch11.1-1080i-h264.ts 30000/1001 "$FRAMES" 5.1 420 384 10000000 "TEST 11.1" \
  -c:v libx264 -preset veryfast -flags +ilme+ildct -x264-params "tff=1:weightp=0:nal-hrd=cbr:keyint=30:min-keyint=30" \
  -a53cc 1 -bf 2 -b:v 7500k -minrate 7500k -maxrate 7500k -bufsize 7500k -pix_fmt yuv420p

# (e, f) Small subchannels: little sound data, so 11 AC-3 frames (0.35 s)
# travel in one packet.
if [ "${SUBCHANNELS:-0}" = 1 ]; then
  MUXARGS="-pes_payload_size 2930"
  tone=460
  for ch in 5.2 7.2; do
    video "ch$ch" "$ch 480i low" 704x480 interlaced 0.0114 \
      -g 15 -b:v 2000k -minrate 2000k -maxrate 2000k -bufsize 1835008 -aspect 4:3
    captions "ch$ch" "CH $ch" 1
    mux "ch$ch" "ch$ch-480i-lowaudio.ts" 30000/1001 "$FRAMES" stereo "$tone" 64 2800000 "TEST $ch"
    tone=$(( tone + 40 ))
  done
fi

ls -l "$OUT"/*.ts
