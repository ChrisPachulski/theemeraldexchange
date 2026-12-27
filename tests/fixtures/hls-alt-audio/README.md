# HLS fixture with two audio renditions

An 8-second, 180p H.264 (baseline) video-only rendition plus two AAC-LC
audio renditions (English: 440 Hz tone, French: 880 Hz tone) behind one
master playlist. The [TV test](../../tv/tv.journey.spec.ts) switches tracks
with a remote. The [mock server](../../tv/fixtures.ts) serves the renditions
that hls.js exposes in the player's Audio menu.

With dependencies and Chromium [installed](../../../clients/README.md),
run the track switch from the repository root.

```sh
npm run test:tv -- tv.journey.spec.ts --grep 'switch the audio track'
```

The files were generated once with ffmpeg 6.1 using only synthetic lavfi
sources. To reproduce them, use a disposable checkout. The command overwrites
the committed files.

```sh
cd tests/fixtures/hls-alt-audio
ffmpeg -y \
  -f lavfi -i "testsrc2=size=320x180:rate=12:duration=8" \
  -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=8" \
  -f lavfi -i "sine=frequency=880:sample_rate=44100:duration=8" \
  -map 0:v -map 1:a -map 2:a \
  -c:v libx264 -profile:v baseline -level 3.0 -pix_fmt yuv420p -g 24 -b:v 80k \
  -c:a aac -b:a 32k -ac 2 \
  -f hls -hls_time 2 -hls_list_size 0 -hls_playlist_type vod \
  -var_stream_map "v:0,agroup:aud a:0,agroup:aud,language:eng,name:English,default:yes a:1,agroup:aud,language:fra,name:French" \
  -master_pl_name master.m3u8 -hls_segment_filename "%v_%03d.mpegts" "%v.m3u8"
```

ffmpeg names the renditions `audio_1` / `audio_2`; `master.m3u8` was then
edited by hand to `NAME="English"` / `NAME="French"`.
