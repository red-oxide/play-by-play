#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2027 Chris Palmer
# SPDX-License-Identifier: AGPL-3.0-only

# Writes the inputs fuzzing starts from to fuzz/corpus/: small made-up files in the
# shapes real ones have. In a script since a formatter would rewrite them, and some are
# broken on purpose. The audio needs ffmpeg, which the flake's fuzz shell has.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p corpus/{align,api,audio,cover,epub,names,text}

# The files of targets/epub.rs, in its order.
{
  printf '\1'
  printf '<package xmlns:dc="d" version="3.0"><metadata><dc:title id="t">Made Up</dc:title><dc:creator id="a" opf:role="aut">Ann Author</dc:creator><meta refines="#a" property="role">aut</meta><meta refines="#a" property="file-as">Author, Ann</meta><meta property="belongs-to-collection" id="s">Saga</meta><meta refines="#s" property="group-position">2</meta><dc:description>&lt;p&gt;One &amp;amp; two&lt;/p&gt;</dc:description><dc:date>2026-11-03</dc:date><dc:identifier>9780306406157</dc:identifier><meta name="cover" content="c"/></metadata><manifest><item id="n" href="nav.xhtml" properties="nav"/><item id="x" href="toc.ncx" media-type="application/x-dtbncx+xml"/><item id="a" href="a.xhtml"/><item id="b" href="b.xhtml"/><item id="c" href="c.jpg" properties="cover-image"/></manifest><spine toc="x"><itemref idref="a"/><itemref idref="b" linear="no"/></spine></package>\0'
  printf '<html xmlns:epub="e"><body><nav epub:type="toc"><ol><li><a href="a.xhtml">Chapter 1</a><ol><li><a href="a.xhtml#s">Part</a></li></ol></li><li><a href="b.xhtml">Chapter 2</a></li></ol></nav></body></html>\0'
  printf '<ncx><navMap><navPoint><navLabel><text>Chapter 1</text></navLabel><content src="a.xhtml"/><navPoint><navLabel><text>In it</text></navLabel><content src="b.xhtml#x"/></navPoint></navPoint></navMap></ncx>\0'
  printf '<html><head><title>x</title><style>p > a {}</style></head><body><p>Some &eacute;&#x2014; text<br/></p><a id="s" name=old></a><script>if (a < b) "</p>"</script><![CDATA[more]]></body></html>\0'
  printf '<html><body><!-- no --><p id="x">Then more.</body>\0'
  printf '\xff\xd8\xff\xe0'
} >corpus/epub/files

cat >corpus/text/html <<'EOF'
<div>Description with <b>tags</b> &amp; entities&nbsp;<br>and "quotes' <a title="x > y" href=z>link</a><p>Next</p><style>x</style></div>
EOF
cat >corpus/text/json <<'EOF'
{"title":"Made Up","subtitle":null,"authors":["Ann Author"],"narrators":["Bob"],"series":["Saga #2","Other"],"genres":["Novel"],"publishedYear":"2026","description":"<p>x</p>","isbn":"978-0-306-40615-7","asin":"B000000000","language":"en","tags":[]}
EOF
printf 'Author, Ann & Bob Other/Saga/Vol. 2 - 2026 - Made Up - A Subtitle {Carol Reader} [B000000000].m4b' >corpus/text/path
printf '<package><metadata><dc:title xmlns:dc="d">A</dc:title><meta name="calibre:series" content="Saga"/><meta name="calibre:series_index" content="2.0"/></metadata></package>' >corpus/text/opf
printf 'What? A "Book": 1/2\n.Some: Series \n1.5\n' >corpus/names/one
printf '@..\n#\n/../x\n' >corpus/names/two
printf '\200\200\4\4\1\0\100\200\300\0\1\2\3\0\0\0\1\1\100\2\0\200\3\2\300\177\177' >corpus/align/one
printf '\24\0\0\1\10\4\4\4\4\4\4\4\30\5\1\4\4\4\50\0\2\4\4\100\4\4\60\1\1\4' >corpus/api/one
head -c 600 /dev/zero | tr '\0' '\5' >corpus/api/long
if command -v openssl >/dev/null; then openssl rand 2000 >corpus/api/random; fi

if ! command -v ffmpeg >/dev/null; then
  echo "no ffmpeg, so no audio or covers to start from" >&2
  exit 0
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cat >"$work/chapters" <<'EOF'
;FFMETADATA1
title=Made Up
artist=Ann Author
album=Made Up
composer=Bob Reader
comment=<p>About it</p>
date=2026
[CHAPTER]
TIMEBASE=1/1000
START=0
END=500
title=Chapter 1
[CHAPTER]
TIMEBASE=1/1000
START=500
END=1000
title=Chapter 2
EOF
make() { ffmpeg -nostdin -loglevel error -y "$@"; }
make -f lavfi -i color=red:s=16x16 -frames:v 1 "$work/c.jpg"
make -f lavfi -i color=blue:s=16x16 -frames:v 1 corpus/cover/image.png
cp "$work/c.jpg" corpus/cover/image.jpg
make -f lavfi -i color=blue:s=16x16 -frames:v 1 corpus/cover/image.webp 2>/dev/null || rm -f corpus/cover/image.webp
# In the order of targets/audio.rs, which the first byte says.
number=0
for type in m4b mp3 flac ogg opus wav aac aiff wma; do
  format=()
  [[ $type == ogg ]] && format=(-c:a flac)
  [[ $type == opus ]] && format=(-c:a opus -strict -2 -ar 48000 -ac 2)
  if make -f lavfi -i "sine=d=1:r=8000" -i "$work/chapters" -map 0:a -map_metadata 1 -map_chapters 1 "${format[@]}" "$work/a.$type" 2>/dev/null; then
    printf '%b' "\\0$number" | cat - "$work/a.$type" >"corpus/audio/$type"
  fi
  # Octal, as printf wants it.
  number=$(printf %o $((8#$number + 1)))
done
if make -i "$work/a.m4b" -i "$work/c.jpg" -map 0:a -map 1:v -c copy -disposition:v attached_pic "$work/b.m4b" 2>/dev/null; then
  {
    printf '\0'
    cat "$work/b.m4b"
  } >corpus/audio/m4b-cover
fi
if make -i "$work/a.mp3" -i "$work/c.jpg" -map 0:a -map 1:v -c copy "$work/b.mp3" 2>/dev/null; then
  {
    printf '\1'
    cat "$work/b.mp3"
  } >corpus/audio/mp3-cover
fi
