#!/bin/sh
# Entrypoint of the Stratum Lite image.
#
# Started as root (the default): makes everything in /data owned by the app
# user (10001) if anything is not, joins the group that owns the Docker
# socket (its id differs between Debian, Unraid, Synology and Docker
# Desktop), then drops to uid 10001 and runs `stratum` with the given
# arguments.
# Started as another user (`user:` in Compose): runs `stratum` directly.
set -eu

APP_UID=10001
APP_GID=10001
DATA_DIR="${STRATUM_DATA_DIR:-/data}"

if [ "$(id -u)" != "0" ]; then
    exec /app/stratum "$@"
fi

mkdir -p "$DATA_DIR"
# Any file or folder not owned by the app user (for example a backup copied
# in as root) would make writes fail later, so check the whole tree.
if [ -n "$(find "$DATA_DIR" ! -uid "$APP_UID" -print -quit)" ]; then
    echo "lite-entrypoint: giving $DATA_DIR to uid $APP_UID"
    if ! chown -R "$APP_UID:$APP_GID" "$DATA_DIR"; then
        echo "lite-entrypoint: cannot change the owner of $DATA_DIR to uid $APP_UID." >&2
        echo "  Fix it on the host: sudo chown -R $APP_UID:$APP_GID <the host folder mounted at $DATA_DIR>" >&2
        echo "  or run the container as the folder's owner (Compose: user: \"<uid>:<gid>\")." >&2
        exit 1
    fi
fi

groups="$APP_GID"
docker_host="${DOCKER_HOST:-unix:///var/run/docker.sock}"
socket=""
case "$docker_host" in
    unix://*) socket="${docker_host#unix://}" ;;
    /*) socket="$docker_host" ;;
esac
if [ -n "$socket" ] && [ -S "$socket" ]; then
    socket_gid="$(stat -c %g "$socket")"
    if [ "$socket_gid" != "$APP_GID" ]; then
        groups="$socket_gid,$APP_GID"
    fi
    # The collector needs read and write access to the socket. Check it as
    # the app user with the groups it will have.
    if ! setpriv --reuid="$APP_UID" --regid="$APP_GID" --groups="$groups" \
        -- sh -c 'test -r "$1" && test -w "$1"' check "$socket"; then
        echo "lite-entrypoint: warning: $socket is mounted but uid $APP_UID cannot read and write it" >&2
        echo "  (socket owner $(stat -c %u:%g "$socket"), mode $(stat -c %a "$socket")), so the Docker collector cannot read container logs." >&2
        echo "  Give the socket's group read and write access, or use docker-compose.lite-proxy.yml." >&2
    fi
fi

exec setpriv --reuid="$APP_UID" --regid="$APP_GID" --groups="$groups" \
    --inh-caps=-all --no-new-privs -- /app/stratum "$@"
