#!/bin/bash
# Prints the licences of everything that is in the program, each text once: licenses.sh <target>.
# They are the files that each crate comes with. Where one has none, its repository's is in scripts/licenses.
set -euo pipefail
shopt -s nullglob nocaseglob
cd "$(dirname "$0")/.."
cargo_home=${CARGO_HOME:-$HOME/.cargo}
list=$(mktemp)
trap 'rm -f "$list"' EXIT
files=()
crates=$(cargo tree --locked --package lws-fuse --target "$1" --edges normal --prefix none --format '{p}|{l}')
while IFS='|' read -r crate license; do
    read -r name version source <<< "${crate/ (proc-macro)/}"
    version=${version#v}
    case $source in
        *github.com/ebremer/lws-client*)
            revision=${source##*#}
            found=("$cargo_home"/git/checkouts/lws-client-*/"${revision:0:7}"/LICENSE)
            ;;
        \(*) continue ;; # of this workspace, whose licence is in the file LICENSE
        *)
            from=("$cargo_home"/registry/src/*/"$name-$version")
            found=("$from"/{licen[cs]e,unlicense,copying,copyright,notice}* "$from"/aws-lc/licen[cs]e* "$from"/aws-lc/third_party/*/licen[cs]e*)
            ;;
    esac
    [ ${#found[@]} -gt 0 ] || found=("scripts/licenses/$name".txt)
    [ ${#found[@]} -gt 0 ] || { echo "$name $version has no licence file: add scripts/licenses/$name.txt" >&2 && exit 1; }
    for file in "${found[@]}"; do
        [ -f "$file" ] || continue
        files+=("$file")
        echo "$name $version ($license)" >> "$list"
    done
done < <(sed 's/ (\*)//' <<< "$crates" | sort -u)
if [[ $1 == *-musl ]]; then # the C library, which comes with Rust
    files+=(scripts/licenses/musl.txt)
    echo "musl (MIT)" >> "$list"
fi
for file in scripts/licenses/*.txt; do # which were fetched by hand
    grep -qi "permission is hereby granted" "$file" || { echo "$file is not a licence" >&2 && exit 1; }
done
echo "What lws-fuse is built from, besides Rust's standard library, and the licences of it."
echo "Where there is a choice of licences, lws-fuse uses the MIT licence if it is one of them."
awk -v list="$list" '
    function keep() {
        if (of == "") return
        if (!(text in users)) order[++count] = text
        if (index(users[text], "  " of "\n") == 0) users[text] = users[text] "  " of "\n"
    }
    FNR == 1 { keep(); getline of < list; text = "" }
    { sub(/\r$/, ""); sub(/[ \t]+$/, ""); text = text $0 "\n" }
    END {
        keep()
        for (i = 1; i <= count; i++) {
            print "\n" sprintf("%80s", "") "\n" users[order[i]]
            print order[i]
        }
    }' "${files[@]}" | sed -E 's/^ {80}$/--------------------------------------------------------------------------------/'
