#!/usr/bin/env bash
# Downloads the reference media the tests and examples use, into $CINEVALE_MEDIA (default ~/.cache/cinevale-media),
# outside the repository. Only openly licensed Big Buck Bunny files (CC BY 3.0, (c) Blender Foundation,
# peach.blender.org). Every download is checked against a pinned SHA-256; a mismatch stops the script.
#
# Makes:
#   bbb-1080p-h264-30s.mp4  30 s cut (from 2:00, stream copy) of the official 1080p 30 fps "sunflower" release:
#                           H.264 + MP3 stereo + AC-3 5.1 (two audio tracks)
#   bbb-1080p-hevc-10s.mp4  a 10 s 1080p HEVC encode of Big Buck Bunny from test-videos.co.uk
#
# The official file is 276 MB; it stays in $CINEVALE_MEDIA/src so a rerun doesn't fetch it again (delete it
# after if space matters). Needs curl, sha256sum and ffmpeg.
set -euo pipefail

media="${CINEVALE_MEDIA:-$HOME/.cache/cinevale-media}"
src="$media/src"
mkdir -p "$src"

# fetch <url> <file name> <sha256>: download beside, check, then rename into place.
fetch() {
    local url="$1" name="$2" sum="$3" dest="$src/$2"
    if [[ -f "$dest" ]] && echo "$sum  $dest" | sha256sum --check --status; then
        echo "have $name"
        return
    fi
    echo "downloading $name from $url"
    curl --fail --location --silent --show-error --retry 3 --output "$dest.part" "$url"
    if ! echo "$sum  $dest.part" | sha256sum --check --status; then
        echo "SHA-256 mismatch for $name: not using it" >&2
        rm -f "$dest.part"
        exit 1
    fi
    mv "$dest.part" "$dest"
}

fetch "http://distribution.bbb3d.renderfarming.net/video/mp4/bbb_sunflower_1080p_30fps_normal.mp4" \
    bbb_sunflower_1080p_30fps_normal.mp4 \
    2c56cd32f709d1da3b93302381736b26ffb0da916b5bde950134b863a93ea5e7
fetch "https://test-videos.co.uk/vids/bigbuckbunny/mp4/h265/1080/Big_Buck_Bunny_1080_10s_10MB.mp4" \
    Big_Buck_Bunny_1080_10s_10MB.mp4 \
    571e07bb108a5445fea2be90c6f4e2f04b15a073309dade6b58ae0f292cc6092

# Stream copy, no re-encode: the cut starts at the keyframe at or before 2:00. All streams kept.
if [[ ! -f "$media/bbb-1080p-h264-30s.mp4" ]]; then
    ffmpeg -nostdin -loglevel error -ss 120 -i "$src/bbb_sunflower_1080p_30fps_normal.mp4" -t 30 -map 0 -c copy \
        -map_metadata -1 -fflags +bitexact "$media/bbb-1080p-h264-30s.mp4.part.mp4"
    mv "$media/bbb-1080p-h264-30s.mp4.part.mp4" "$media/bbb-1080p-h264-30s.mp4"
fi
cp -f "$src/Big_Buck_Bunny_1080_10s_10MB.mp4" "$media/bbb-1080p-hevc-10s.mp4"

echo "reference media in $media:"
ls -l "$media"/*.mp4
