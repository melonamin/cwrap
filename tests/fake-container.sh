#!/bin/sh
# Stand-in for Apple's `container` CLI. State lives in $FAKE_STATE; files named
# fail-* there make the matching operation fail. Guest commands run on the host.
S=$FAKE_STATE
mkdir -p "$S/c" "$S/v"
echo "$*" >> "$S/log"
fail() { [ ! -e "$S/fail-$1" ] || { echo "Error: injected $1 failure" >&2; exit 1; }; }
for last in "$@"; do :; done

labels() { # prints the --label options as a JSON object body
  sep=
  while [ $# -gt 0 ]; do
    if [ "$1" = --label ]; then
      printf '%s"%s":"%s"' "$sep" "${2%%=*}" "${2#*=}"; sep=,
      shift
    fi
    shift
  done
}

case "$1 $2" in
  "--version ") echo "container CLI version 1.8.0 (build: release)" ;;
  "system status")
    [ ! -e "$S/stopped" ] || { echo "apiserver is not running"; exit 1; }
    echo '{"status":"running","server":{"version":"1.8.0"}}' ;;
  "system start") fail service; rm -f "$S/stopped" ;;
  "image inspect")
    [ -e "$S/digest" ] || { echo "Error: image not found: $3" >&2; exit 1; }
    echo "[{\"configuration\":{\"descriptor\":{\"digest\":\"$(cat "$S/digest")\"}}}]" ;;
  "build --platform") fail build ;;
  "volume create") labels "$@" > "$S/v/$last" ;;
  "volume delete") rm "$S/v/$3" ;;
  "volume list")
    out=
    for f in "$S"/v/*; do
      [ -e "$f" ] || continue
      out="$out${out:+,}{\"id\":\"${f##*/}\",\"configuration\":{\"labels\":{$(cat "$f")}}}"
    done
    echo "[$out]" ;;
  "list --all")
    out=
    for f in "$S"/c/*.labels; do
      [ -e "$f" ] || continue
      id=${f##*/}; id=${id%.labels}
      grep -q "\"${6%%=*}\":\"${6#*=}\"" "$f" || continue
      out="$out${out:+,}{\"id\":\"$id\",\"configuration\":{\"labels\":{$(cat "$f")},\"image\":{\"reference\":\"img\",\"descriptor\":{\"digest\":\"d\"}}},\"status\":{\"state\":\"$(cat "$S/c/$id.state")\"}}"
    done
    echo "[$out]" ;;
  create\ *)
    fail create
    shift; name=$2
    set -- create "$@"
    for option in "$@"; do
      case "$option" in
        --name|--init|--uid|--gid|--workdir|--cpus|--memory|--label|--network|--mount) ;;
        --cap-drop|--masked-path|--read-only-path|--env|--ssh|--entrypoint) ;;
        --*) echo "Error: Unknown option '$option'" >&2; exit 64 ;;
      esac
    done
    sleep 0.1 # widens the window that the workspace lock must cover
    [ ! -e "$S/c/$3.labels" ] || { echo "Error: exists" >&2; exit 1; }
    labels "$@" > "$S/c/$3.labels"; echo stopped > "$S/c/$3.state" ;;
  start\ *)
    [ ! -e "$S/fail-start" ] || ! grep -q "^$2\$" "$S/fail-start" || { echo "Error: injected" >&2; exit 1; }
    echo running > "$S/c/$2.state" ;;
  stop\ *) echo stopped > "$S/c/$2.state" ;;
  "delete --force") rm "$S/c/$3.labels" "$S/c/$3.state" ;;
  run\ *) fail volume-init ;;
  exec\ *)
    shift
    while :; do
      case "$1" in
        --interactive|--tty) shift ;;
        --*) shift 2 ;;
        *) break ;;
      esac
    done
    [ "$(cat "$S/c/$1.state")" = running ] || { echo "Error: not running" >&2; exit 1; }
    shift
    exec "$@" ;;
  *) echo "fake: unhandled: $*" >&2; exit 64 ;;
esac
