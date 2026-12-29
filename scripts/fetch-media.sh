#!/usr/bin/env bash
# Downloads and makes the reference media the tests and examples use, into $CINEVALE_MEDIA (default
# ~/.cache/cinevale-media), outside the repository. Only openly licensed Big Buck Bunny material (CC BY 3.0,
# (c) Blender Foundation, peach.blender.org). Every download is checked against a pinned SHA-256; a mismatch stops
# the script.
#
# Downloaded:
#   bbb-1080p-h264-30s.mp4   30 s cut (from 2:00, stream copy) of the official 1080p 30 fps "sunflower" release:
#                            H.264 + MP3 stereo + AC-3 5.1 (two audio tracks); colour untagged
#   bbb-1080p-hevc-10s.mp4   10 s 1080p HEVC 8-bit encode, from test-videos.co.uk
#   bbb-1080p-vp9-10s.webm   10 s 1080p VP9 (WebM) encode, from test-videos.co.uk
#   bbb-1080p-av1-10s.mp4    10 s 1080p AV1 encode, from test-videos.co.uk
#
# SYNTHETIC: made here with ffmpeg from the official release (from 2:00). No openly licensed source was at hand for
# these, so they test decoding, tags and conversion, not real HDR grading:
#   bbb-480p-bt601-10s.mp4   854x480 H.264, re-matrixed to BT.601 and tagged smpte170m (SD)
#   bbb-1080p-hevc10-10s.mp4 HEVC Main 10, BT.709 limited range, tagged (10-bit SDR)
#   bbb-2160p-pq-10s.mp4     3840x2160 HEVC Main 10, BT.2020 + SMPTE ST 2084 (HDR10) with SDR white placed at
#                            203 nits (BT.2408), so nothing is brighter than reference white
#   bbb-1080p-hlg-10s.mp4    HEVC Main 10, BT.2020 + ARIB STD-B67 (HLG)
#   bbb-720p-yuvj420p-10s.mp4 1280x720 H.264 in full-range "JPEG" yuvj420p, as many phone and screen recordings
#                            are (lumina decodes it to RGBA)
#   bbb-2160p-hevc-10s.mp4   3840x2160 HEVC Main (8-bit), BT.709 limited range, tagged (hardware decoding measurements)
#   bbb-1080p-h264-2min.mp4  2 min stream copy of the release from 2:00, like the 30 s cut (timing drift check)
#   bbb-1080p-tracks-30s.mkv the H.264 cut remuxed to Matroska with both audio tracks and two subtitle tracks
#                            written by this script (SRT English, ASS French; the subtitle text is ours, CC0)
#
# The official file is 276 MB; it stays in $CINEVALE_MEDIA/src so a rerun doesn't fetch it again (delete it after if
# space matters). Needs curl, sha256sum and ffmpeg with libx264, libx265 and zscale (libzimg).
set -euo pipefail

media="${CINEVALE_MEDIA:-$HOME/.cache/cinevale-media}"
src="$media/src"
mkdir -p "$src"

# fetch <url> <file name> <sha256>: download beside (resuming), check, then rename into place.
fetch() {
    local url="$1" name="$2" sum="$3" dest="$src/$2"
    if [[ -f "$dest" ]] && echo "$sum  $dest" | sha256sum --check --status; then
        echo "have $name"
        return
    fi
    echo "downloading $name from $url"
    curl --fail --location --silent --show-error --retry 3 --continue-at - --output "$dest.part" "$url"
    if ! echo "$sum  $dest.part" | sha256sum --check --status; then
        echo "SHA-256 mismatch for $name: not using it" >&2
        rm -f "$dest.part"
        exit 1
    fi
    mv "$dest.part" "$dest"
}

# derive <output name> <ffmpeg arguments...>: ffmpeg into a .part file, renamed into place when complete.
derive() {
    local name="$1" part="$media/$1.part.${1##*.}"
    shift
    if [[ -f "$media/$name" ]]; then
        echo "have $name"
        return
    fi
    echo "making $name"
    ffmpeg -nostdin -loglevel error -y "$@" -map_metadata -1 -fflags +bitexact "$part"
    mv "$part" "$media/$name"
}

available="$(ffmpeg -hide_banner -encoders 2>/dev/null; ffmpeg -hide_banner -filters 2>/dev/null)"
for needed in libx264 libx265 zscale; do
    [[ "$available" == *" $needed "* ]] || { echo "ffmpeg lacks $needed (zscale needs libzimg)" >&2; exit 1; }
done

bbb="$src/bbb_sunflower_1080p_30fps_normal.mp4"
fetch "http://distribution.bbb3d.renderfarming.net/video/mp4/bbb_sunflower_1080p_30fps_normal.mp4" \
    bbb_sunflower_1080p_30fps_normal.mp4 \
    2c56cd32f709d1da3b93302381736b26ffb0da916b5bde950134b863a93ea5e7
fetch "https://test-videos.co.uk/vids/bigbuckbunny/mp4/h265/1080/Big_Buck_Bunny_1080_10s_10MB.mp4" \
    Big_Buck_Bunny_1080_10s_10MB.mp4 \
    571e07bb108a5445fea2be90c6f4e2f04b15a073309dade6b58ae0f292cc6092
fetch "https://test-videos.co.uk/vids/bigbuckbunny/webm/vp9/1080/Big_Buck_Bunny_1080_10s_10MB.webm" \
    Big_Buck_Bunny_1080_10s_10MB.webm \
    7ae3e0ea86bdd7bc1d780a9ea795a80d8cbc47e308fafc67239be8772509e2e7
fetch "https://test-videos.co.uk/vids/bigbuckbunny/mp4/av1/1080/Big_Buck_Bunny_1080_10s_10MB.mp4" \
    Big_Buck_Bunny_1080_10s_10MB_av1.mp4 \
    f744af18cd846252439c0ed851ca9f4938dcc73b68a38a5daefa700e9645e0a0

cp -f "$src/Big_Buck_Bunny_1080_10s_10MB.mp4" "$media/bbb-1080p-hevc-10s.mp4"
cp -f "$src/Big_Buck_Bunny_1080_10s_10MB.webm" "$media/bbb-1080p-vp9-10s.webm"
cp -f "$src/Big_Buck_Bunny_1080_10s_10MB_av1.mp4" "$media/bbb-1080p-av1-10s.mp4"

# Stream copy, no re-encode: the cut starts at the keyframe at or before 2:00. All streams kept.
derive bbb-1080p-h264-30s.mp4 -ss 120 -i "$bbb" -t 30 -map 0 -c copy

# The release is untagged BT.709 limited range; every synthetic clip starts from that.
cut=(-ss 120 -i "$bbb" -t 10 -an)
# zscale needs the source's (untagged) colour said explicitly.
tag709="setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv"
x265_10=(-c:v libx265 -preset ultrafast -pix_fmt yuv420p10le -tag:v hvc1)
derive bbb-480p-bt601-10s.mp4 "${cut[@]}" \
    -vf "scale=854:480:in_color_matrix=bt709:out_color_matrix=bt601:in_range=tv:out_range=tv" \
    -c:v libx264 -preset veryfast -crf 20 -pix_fmt yuv420p \
    -x264-params "colorprim=smpte170m:transfer=smpte170m:colormatrix=smpte170m" \
    -color_primaries smpte170m -color_trc smpte170m -colorspace smpte170m -color_range tv
derive bbb-1080p-hevc10-10s.mp4 "${cut[@]}" -vf "format=yuv420p10le" "${x265_10[@]}" \
    -x265-params "colorprim=bt709:transfer=bt709:colormatrix=bt709:range=limited:log-level=error" \
    -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv
# zscale: BT.709 to linear light (1.0 = SDR white), then BT.2020 primaries and PQ with 1.0 = 203 nits.
derive bbb-2160p-pq-10s.mp4 "${cut[@]}" \
    -vf "$tag709,zscale=w=3840:h=2160:f=spline36:t=linear:npl=203,format=gbrpf32le,zscale=p=bt2020:t=smpte2084:m=bt2020nc:r=limited:npl=203,format=yuv420p10le" \
    "${x265_10[@]}" \
    -x265-params "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited:hdr10=1:max-cll=203,203:log-level=error" \
    -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv
derive bbb-1080p-hlg-10s.mp4 "${cut[@]}" \
    -vf "$tag709,zscale=t=linear,format=gbrpf32le,zscale=p=bt2020:t=arib-std-b67:m=bt2020nc:r=limited,format=yuv420p10le" \
    "${x265_10[@]}" \
    -x265-params "colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc:range=limited:log-level=error" \
    -color_primaries bt2020 -color_trc arib-std-b67 -colorspace bt2020nc -color_range tv
# For hardware decoding measurements: 4K HEVC 8-bit SDR (VA-API at the pinned hwmedia decodes 8-bit HEVC only), and
# two minutes of the release (stream copy) to check timing doesn't drift.
derive bbb-2160p-hevc-10s.mp4 "${cut[@]}" -vf "scale=3840:2160:flags=spline" \
    -c:v libx265 -preset ultrafast -crf 18 -pix_fmt yuv420p -tag:v hvc1 \
    -x265-params "colorprim=bt709:transfer=bt709:colormatrix=bt709:range=limited:log-level=error" \
    -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv
derive bbb-1080p-h264-2min.mp4 -ss 120 -i "$bbb" -t 120 -map 0 -c copy
derive bbb-720p-yuvj420p-10s.mp4 "${cut[@]}" \
    -vf "scale=1280:720:in_color_matrix=bt709:out_color_matrix=bt709:in_range=tv:out_range=pc,format=yuvj420p" \
    -c:v libx264 -preset veryfast -crf 20 -pix_fmt yuvj420p \
    -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range pc

cat > "$src/tracks-en.srt" <<'EOF'
1
00:00:01,000 --> 00:00:04,000
Subtitle test, English track: line one.

2
00:00:05,000 --> 00:00:08,000
Second line, <i>in italics</i>.
EOF
cat > "$src/tracks-fr.ass" <<'EOF'
[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,DejaVu Sans,64,&H0000FFFF,&H000000FF,&H00000000,&H80000000,-1,0,0,0,100,100,0,0,1,3,1,8,40,40,60,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,Piste de test, en haut et en jaune.
Dialogue: 0,0:00:05.00,0:00:08.00,Default,,0,0,0,,{\an2\c&H00FF00&}Deuxième ligne, en bas et en vert.
EOF
derive bbb-1080p-tracks-30s.mkv -i "$media/bbb-1080p-h264-30s.mp4" -i "$src/tracks-en.srt" -i "$src/tracks-fr.ass" \
    -map 0 -map 1 -map 2 -c copy -c:s:0 srt -c:s:1 ass \
    -metadata:s:s:0 language=eng -metadata:s:s:1 language=fra

echo "reference media in $media:"
ls -l "$media"/*.mp4 "$media"/*.webm "$media"/*.mkv
