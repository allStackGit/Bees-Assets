#!/usr/bin/env bash
set -euo pipefail

DEFAULT_INSTALL_ROOT="__BEES_LINUX_INSTALL_ROOT__"
DEFAULT_TORCH_DEVICE="__BEES_TORCH_DEVICE__"
TAILNET_LEARNER="__BEES_TAILNET_LEARNER__"
TAILNET_BOOTSTRAP_PORT="__BEES_TAILNET_BOOTSTRAP_PORT__"
CONTROL_PORT="__BEES_CONTROL_PORT__"
BROKER_PORT="__BEES_BROKER_PORT__"
GAMEPLAY_PORT="__BEES_GAMEPLAY_PORT__"
BUNDLED_TAILNET_BRIDGE="__BEES_TAILNET_BRIDGE_FILE__"
TAILNET_BRIDGE_SHA256="__BEES_TAILNET_BRIDGE_SHA256__"
BOOTSTRAP_TOKEN="__BEES_BOOTSTRAP_TOKEN__"

COMMAND="start"
ENVS=""
AUTO_ENVS=0
UPLOAD_WORKERS=2
UPLOAD_WORKERS_SUPPLIED=0
ACTORS=1
ACTORS_SUPPLIED=0
NO_DIAGNOSTICS=0
INSTALL_ROOT="$DEFAULT_INSTALL_ROOT"
TORCH_DEVICE="$DEFAULT_TORCH_DEVICE"
TORCH_THREADS=""
TORCH_THREADS_SUPPLIED=0
NO_AUTOSTART=0

usage() {
    cat <<'EOF'
Usage: bees-remote-worker.sh [start|stop] [options]

Commands:
  start                  Start the worker in the background (default).
  stop                   Gracefully stop the background worker.

Options:
  --envs N               Set the Unity environment target (1-64); live-resize if already running.
  --auto-envs            Opt into continuous environment-count tuning (off by default).
  --upload-workers N     Concurrent WAN upload threads per actor (1-4; default 2).
  --actors N             Independent WAN actor processes (1-8; default 1); requires stop/start to change.
  --no-diagnostics       Disable WAN stage profiling and optional host CPU sampling.
  --install-root PATH    Local Linux worker installation directory.
  --torch-device DEVICE  Local inference device, normally cpu or cuda.
  --torch-threads N      PyTorch CPU intra-op threads per actor (1-64; restart required).
  --no-autostart          Do not register this worker to restart after reboot/login.
  -h, --help             Show this help.
EOF
}

if [[ $# -gt 0 && ( "$1" == "start" || "$1" == "stop" ) ]]; then
    COMMAND="$1"
    shift
fi

while [[ $# -gt 0 ]]; do
    case "$1" in
        --envs) ENVS="$2"; shift 2 ;;
        --auto-envs) AUTO_ENVS=1; shift ;;
        --upload-workers) UPLOAD_WORKERS="$2"; UPLOAD_WORKERS_SUPPLIED=1; shift 2 ;;
        --actors) ACTORS="$2"; ACTORS_SUPPLIED=1; shift 2 ;;
        --no-diagnostics) NO_DIAGNOSTICS=1; shift ;;
        --install-root) INSTALL_ROOT="$2"; shift 2 ;;
        --torch-device) TORCH_DEVICE="$2"; shift 2 ;;
        --torch-threads) TORCH_THREADS="$2"; TORCH_THREADS_SUPPLIED=1; shift 2 ;;
        # Accept the old autostart monitor's argument while disabling CPU gradients.
        --learning-cpus) shift 2 ;;
        --no-autostart) NO_AUTOSTART=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

for value in "$INSTALL_ROOT" "$TORCH_DEVICE" "$TAILNET_LEARNER" "$TAILNET_BOOTSTRAP_PORT" "$CONTROL_PORT" "$BROKER_PORT" "$GAMEPLAY_PORT" "$BUNDLED_TAILNET_BRIDGE" "$TAILNET_BRIDGE_SHA256" "$BOOTSTRAP_TOKEN"; do
    if [[ "$value" == __BEES_* ]]; then
        echo "error: launcher is not configured. Copy the generated .sh file from B:\\Bees\\Remote after running bees.ps1 start." >&2
        exit 2
    fi
done

is_uint() { [[ "$1" =~ ^[0-9]+$ ]]; }
if [[ -n "$ENVS" ]] && { ! is_uint "$ENVS" || (( ENVS < 1 || ENVS > 64 )); }; then
    echo "error: --envs must be in 1-64 when specified" >&2
    exit 2
fi
if ! is_uint "$UPLOAD_WORKERS" || (( UPLOAD_WORKERS < 1 || UPLOAD_WORKERS > 4 )); then
    echo "error: --upload-workers must be in 1-4" >&2
    exit 2
fi
if [[ -n "$TORCH_THREADS" ]] && { ! is_uint "$TORCH_THREADS" || (( TORCH_THREADS < 1 || TORCH_THREADS > 64 )); }; then
    echo "error: --torch-threads must be in 1-64" >&2
    exit 2
fi
if ! is_uint "$ACTORS" || (( ACTORS < 1 || ACTORS > 8 )); then
    echo "error: --actors must be in 1-8" >&2
    exit 2
fi
if [[ -n "$ENVS" ]] && (( ENVS < ACTORS )); then
    echo "error: --envs must be at least --actors" >&2
    exit 2
fi
if (( AUTO_ENVS )) && [[ -n "$ENVS" ]]; then
    echo "error: --auto-envs cannot be combined with --envs" >&2
    exit 2
fi
for port in "$TAILNET_BOOTSTRAP_PORT" "$CONTROL_PORT" "$BROKER_PORT" "$GAMEPLAY_PORT"; do
    if ! is_uint "$port" || (( port < 1 || port > 65535 )); then
        echo "error: configured Bees ports must be in 1-65535" >&2
        exit 2
    fi
done

if [[ "$INSTALL_ROOT" == "~" ]]; then
    INSTALL_ROOT="$HOME"
elif [[ "$INSTALL_ROOT" == "~/"* ]]; then
    INSTALL_ROOT="$HOME/${INSTALL_ROOT#~/}"
elif [[ "$INSTALL_ROOT" != /* ]]; then
    INSTALL_ROOT="$HOME/$INSTALL_ROOT"
fi

have() { command -v "$1" >/dev/null 2>&1; }

AUTOSTART_UNIT="$HOME/.config/systemd/user/bees-training-worker.service"
AUTOSTART_MARKER="$INSTALL_ROOT/remote-autostart.enabled"
AUTOSTART_MONITOR="$INSTALL_ROOT/Launcher/bees-remote-monitor.sh"
AUTOSTART_MONITOR_LOG="$INSTALL_ROOT/Logs/remote-monitor.log"
AUTOSTART_CHILD="${BEES_AUTOSTART_CHILD:-0}"

systemd_quote() {
    local value="$1"
    value="${value//\\/\\\\}"
    value="${value//\"/\\\"}"
    printf '"%s"' "$value"
}

remove_remote_autostart() {
    rm -f "$AUTOSTART_MARKER"
    if have systemctl; then
        systemctl --user disable bees-training-worker.service >/dev/null 2>&1 || true
        systemctl --user stop bees-training-worker.service >/dev/null 2>&1 || true
    fi
    rm -f "$AUTOSTART_UNIT"
    if have systemctl; then
        systemctl --user daemon-reload >/dev/null 2>&1 || true
    fi
}

install_remote_autostart() {
    if [[ "$AUTOSTART_CHILD" == "1" ]]; then
        return
    fi
    if (( NO_AUTOSTART )); then
        remove_remote_autostart
        return
    fi
    local launcher="${BEES_REMOTE_LAUNCHER_PATH:-}"
    if [[ -z "$launcher" || ! -f "$launcher" ]]; then
        echo "warning: copied launcher path is unavailable; reboot autostart could not be registered." >&2
        return
    fi
    if ! have systemctl; then
        echo "warning: systemd user services are unavailable; reboot autostart could not be registered." >&2
        return
    fi
    mkdir -p "$(dirname "$AUTOSTART_UNIT")" "$(dirname "$AUTOSTART_MONITOR")" "$(dirname "$AUTOSTART_MONITOR_LOG")"
    printf 'enabled\n' > "$AUTOSTART_MARKER"

    local q_marker q_launcher q_install q_torch q_threads q_log
    printf -v q_marker '%q' "$AUTOSTART_MARKER"
    printf -v q_launcher '%q' "$launcher"
    printf -v q_install '%q' "$INSTALL_ROOT"
    printf -v q_torch '%q' "$TORCH_DEVICE"
    printf -v q_threads '%q' "$TORCH_THREADS"
    printf -v q_log '%q' "$AUTOSTART_MONITOR_LOG"
    cat > "$AUTOSTART_MONITOR" <<EOF
#!/usr/bin/env bash
set -u
MARKER=$q_marker
LAUNCHER=$q_launcher
INSTALL_ROOT=$q_install
TORCH_DEVICE=$q_torch
TORCH_THREADS=$q_threads
MONITOR_LOG=$q_log
CONTROL_PORT=$CONTROL_PORT
ENVS=$ENVS
AUTO_ENVS=$AUTO_ENVS
UPLOAD_WORKERS=$UPLOAD_WORKERS
ACTORS=$ACTORS
NO_DIAGNOSTICS=$NO_DIAGNOSTICS

supervisor_alive() {
    local pid_file="\$INSTALL_ROOT/remote-worker.pid"
    local pid="" part="" command_line=""
    [[ -f "\$pid_file" ]] || return 1
    IFS= read -r pid < "\$pid_file" || true
    [[ "\$pid" =~ ^[0-9]+$ ]] || return 1
    kill -0 "\$pid" 2>/dev/null || return 1
    [[ -r "/proc/\$pid/cmdline" ]] || return 1
    while IFS= read -r -d '' part; do
        command_line+="\$part "
    done < "/proc/\$pid/cmdline"
    [[ "\$command_line" == *"bees_managed_remote_worker.py"* && "\$command_line" == *"\$INSTALL_ROOT"* ]]
}

control_probe_once() {
    local python="\$INSTALL_ROOT/.venv/bin/python"
    local token_file="\$INSTALL_ROOT/Secrets/training-worker.token"
    [[ -x "\$python" && -s "\$token_file" ]] || return 1
    "\$python" - "\$CONTROL_PORT" "\$token_file" "\$INSTALL_ROOT" <<'PY'
import json
import socket
import sys
import urllib.request
from pathlib import Path

port, token_file, install_root = sys.argv[1], sys.argv[2], sys.argv[3]
try:
    token = Path(token_file).read_text(encoding="utf-8").strip()
    actor_key = (Path(install_root) / "actor-key.txt").read_text(
        encoding="ascii"
    ).strip().lower()
    if len(actor_key) != 32 or any(ch not in "0123456789abcdef" for ch in actor_key):
        raise ValueError("invalid actor key")
    trainer_id = f"remote-{socket.gethostname().lower()}-{actor_key[:8]}"
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/status",
        headers={"Authorization": "Bearer " + token},
    )
    with urllib.request.urlopen(request, timeout=3.0) as response:
        status = json.load(response)
    record = next(
        (item for item in status.get("trainers", ())
         if str(item.get("trainer_id", "")) == trainer_id),
        None,
    )
    if not isinstance(record, dict) or bool(record.get("stale", False)):
        raise SystemExit(1)
    desired = status.get("desired") if isinstance(status.get("desired"), dict) else {}
    stalled = (
        bool(desired.get("training_enabled", False))
        and desired.get("pending_release") is None
        and str(record.get("process_state", "")) == "stopped"
        and str(record.get("last_error", "")).startswith("ControlUnavailable:")
    )
    raise SystemExit(1 if stalled else 0)
except Exception:
    raise SystemExit(1)
PY
}

control_healthy() {
    local attempt=0
    for attempt in 1 2 3; do
        control_probe_once && return 0
        (( attempt < 3 )) && sleep 0.5
    done
    return 1
}

launch_worker() {
    local diagnostic_args=() thread_args=()
    if [[ -n "\$TORCH_THREADS" ]]; then
        thread_args+=(--torch-threads "\$TORCH_THREADS")
    fi
    local requested_envs="\$ENVS"
    # The monitor may remain alive while the operator changes fixed capacity.
    # Read the persisted target at each repair, rather than reusing its original count.
    if [[ "\$AUTO_ENVS" == "0" && -r "\$INSTALL_ROOT/remote-worker-envs.request" ]]; then
        local saved_envs=""
        IFS= read -r saved_envs < "\$INSTALL_ROOT/remote-worker-envs.request" || true
        if [[ "\$saved_envs" =~ ^[0-9]+\$ ]] && (( saved_envs >= 1 && saved_envs <= 64 )); then
            requested_envs="\$saved_envs"
        fi
    fi
    if [[ "\$NO_DIAGNOSTICS" == "1" ]]; then
        diagnostic_args+=(--no-diagnostics)
    fi
    if [[ "\$AUTO_ENVS" == "1" ]]; then
        BEES_AUTOSTART_CHILD=1 bash "\$LAUNCHER" start --install-root "\$INSTALL_ROOT" --torch-device "\$TORCH_DEVICE" --upload-workers "\$UPLOAD_WORKERS" --actors "\$ACTORS" --auto-envs "\${thread_args[@]}" "\${diagnostic_args[@]}" >>"\$MONITOR_LOG" 2>&1 || true
    elif [[ -n "\$requested_envs" ]]; then
        BEES_AUTOSTART_CHILD=1 bash "\$LAUNCHER" start --install-root "\$INSTALL_ROOT" --torch-device "\$TORCH_DEVICE" --upload-workers "\$UPLOAD_WORKERS" --actors "\$ACTORS" --envs "\$requested_envs" "\${thread_args[@]}" "\${diagnostic_args[@]}" >>"\$MONITOR_LOG" 2>&1 || true
    else
        BEES_AUTOSTART_CHILD=1 bash "\$LAUNCHER" start --install-root "\$INSTALL_ROOT" --torch-device "\$TORCH_DEVICE" --upload-workers "\$UPLOAD_WORKERS" --actors "\$ACTORS" "\${thread_args[@]}" "\${diagnostic_args[@]}" >>"\$MONITOR_LOG" 2>&1 || true
    fi
}

CONTROL_FAILURES=0
while [[ -f "\$MARKER" ]]; do
    if ! supervisor_alive; then
        CONTROL_FAILURES=0
        launch_worker
    elif control_healthy; then
        CONTROL_FAILURES=0
    else
        CONTROL_FAILURES=\$((CONTROL_FAILURES + 1))
        if (( CONTROL_FAILURES >= 3 )); then
            printf '[Bees remote] watchdog observed repeated authenticated control failures; invoking launcher repair.\n' >>"\$MONITOR_LOG"
            launch_worker
            CONTROL_FAILURES=0
        fi
    fi
    sleep 10
done
EOF
    chmod 700 "$AUTOSTART_MONITOR"

    cat > "$AUTOSTART_UNIT" <<EOF
[Unit]
Description=Bees remote training worker watchdog
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=/bin/bash $(systemd_quote "$AUTOSTART_MONITOR")
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
EOF
    systemctl --user daemon-reload >/dev/null 2>&1 || {
        echo "warning: systemd user manager is unavailable; reboot autostart could not be enabled." >&2
        return
    }
    systemctl --user enable bees-training-worker.service >/dev/null 2>&1 || {
        echo "warning: could not enable Bees user autostart service." >&2
        return
    }
    systemctl --user restart bees-training-worker.service >/dev/null 2>&1 || {
        echo "warning: Bees user watchdog could not be started immediately." >&2
    }

    if have loginctl; then
        local linger=""
        linger="$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null || true)"
        if [[ "$linger" != "yes" ]]; then
            if [[ "$(id -u)" -eq 0 ]]; then
                loginctl enable-linger "$(id -un)" >/dev/null 2>&1 || true
            elif have sudo && sudo -n true >/dev/null 2>&1; then
                sudo -n loginctl enable-linger "$(id -un)" >/dev/null 2>&1 || true
            fi
            linger="$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null || true)"
            if [[ "$linger" != "yes" ]]; then
                echo "warning: Bees autostart is enabled for login, but unattended boot requires: sudo loginctl enable-linger $(id -un)" >&2
            fi
        fi
    fi
}

mkdir -p "$INSTALL_ROOT"

# Manual starts and the user-systemd watchdog can invoke this launcher concurrently. Serialize the
# entire bootstrap/repair transaction so runtime extraction, token replacement, Tailnet state,
# Python environment mutation, and supervisor stop/start cannot overlap.
BOOTSTRAP_LOCK_FILE="$INSTALL_ROOT/remote-bootstrap.lock"
BOOTSTRAP_LOCK_LINK="$INSTALL_ROOT/remote-bootstrap.lock.owner"
BOOTSTRAP_LOCK_METHOD=""
BOOTSTRAP_LOCK_FD=""

acquire_bootstrap_lock() {
    local deadline=$((SECONDS + 60))
    if have flock; then
        exec {BOOTSTRAP_LOCK_FD}>"$BOOTSTRAP_LOCK_FILE"
        if ! flock -w 60 "$BOOTSTRAP_LOCK_FD"; then
            echo "error: another Bees remote bootstrap/repair is still active after 60 seconds." >&2
            exit 1
        fi
        BOOTSTRAP_LOCK_METHOD="flock"
        return
    fi

    # Portable fallback for minimal systems without util-linux flock. The symlink target publishes
    # the owner PID atomically, so there is no mkdir/write gap that can leave an ownerless lock.
    while ! ln -s "$$" "$BOOTSTRAP_LOCK_LINK" 2>/dev/null; do
        local owner=""
        owner="$(readlink "$BOOTSTRAP_LOCK_LINK" 2>/dev/null || true)"
        if [[ "$owner" =~ ^[0-9]+$ ]] && ! kill -0 "$owner" 2>/dev/null; then
            rm -f "$BOOTSTRAP_LOCK_LINK"
            continue
        fi
        if (( SECONDS >= deadline )); then
            echo "error: another Bees remote bootstrap/repair is still active after 60 seconds." >&2
            exit 1
        fi
        sleep 0.25
    done
    BOOTSTRAP_LOCK_METHOD="symlink"
}

release_bootstrap_lock() {
    if [[ "$BOOTSTRAP_LOCK_METHOD" == "flock" && -n "$BOOTSTRAP_LOCK_FD" ]]; then
        flock -u "$BOOTSTRAP_LOCK_FD" >/dev/null 2>&1 || true
        exec {BOOTSTRAP_LOCK_FD}>&-
    elif [[ "$BOOTSTRAP_LOCK_METHOD" == "symlink" ]]; then
        local owner=""
        owner="$(readlink "$BOOTSTRAP_LOCK_LINK" 2>/dev/null || true)"
        if [[ "$owner" == "$$" ]]; then
            rm -f "$BOOTSTRAP_LOCK_LINK"
        fi
    fi
}

acquire_bootstrap_lock
trap release_bootstrap_lock EXIT

SUPERVISOR_PID_FILE="$INSTALL_ROOT/remote-worker.pid"
MANUAL_ENVS_REQUEST_FILE="$INSTALL_ROOT/remote-worker-envs.request"
SHUTDOWN_REQUEST_FILE="$INSTALL_ROOT/remote-worker.stop"
LOGS_ROOT="$INSTALL_ROOT/Logs"
SUPERVISOR_LOG="$LOGS_ROOT/remote-supervisor.log"

recorded_pid() {
    if [[ ! -f "$SUPERVISOR_PID_FILE" ]]; then
        return 1
    fi
    local value=""
    IFS= read -r value < "$SUPERVISOR_PID_FILE" || true
    if [[ ! "$value" =~ ^[0-9]+$ ]] || (( value <= 0 )); then
        return 1
    fi
    printf '%s' "$value"
}

pid_is_supervisor() {
    local pid="$1"
    local part=""
    local command_line=""
    if ! kill -0 "$pid" 2>/dev/null || [[ ! -r "/proc/$pid/cmdline" ]]; then
        return 1
    fi
    while IFS= read -r -d '' part; do
        command_line+="$part "
    done < "/proc/$pid/cmdline"
    [[ "$command_line" == *"bees_managed_remote_worker.py"* && "$command_line" == *"$INSTALL_ROOT"* ]]
}

supervisor_actor_count() {
    local pid="$1" token previous=""
    [[ -r "/proc/$pid/cmdline" ]] || return 1
    while IFS= read -r -d '' token; do
        if [[ "$previous" == "--actors" ]]; then
            printf '%s' "$token"
            return 0
        fi
        previous="$token"
    done < "/proc/$pid/cmdline"
    printf '1'
}

supervisor_is_auto_tuned() {
    local pid="$1" token
    [[ -r "/proc/$pid/cmdline" ]] || return 1
    while IFS= read -r -d '' token; do
        [[ "$token" == "--auto-envs" ]] && return 0
    done < "/proc/$pid/cmdline"
    return 1
}

supervisor_control_probe_once() {
    local python="$INSTALL_ROOT/.venv/bin/python"
    local token_file="$INSTALL_ROOT/Secrets/training-worker.token"
    [[ -x "$python" && -s "$token_file" ]] || return 1
    "$python" - "$CONTROL_PORT" "$token_file" "$INSTALL_ROOT" <<'PY'
import json
import socket
import sys
import urllib.request
from pathlib import Path

port, token_file, install_root = sys.argv[1], sys.argv[2], sys.argv[3]
try:
    token = Path(token_file).read_text(encoding="utf-8").strip()
    actor_key = (Path(install_root) / "actor-key.txt").read_text(
        encoding="ascii"
    ).strip().lower()
    if len(actor_key) != 32 or any(ch not in "0123456789abcdef" for ch in actor_key):
        raise ValueError("invalid actor key")
    trainer_id = f"remote-{socket.gethostname().lower()}-{actor_key[:8]}"
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/status",
        headers={"Authorization": "Bearer " + token},
    )
    with urllib.request.urlopen(request, timeout=3.0) as response:
        status = json.load(response)
    record = next(
        (item for item in status.get("trainers", ())
         if str(item.get("trainer_id", "")) == trainer_id),
        None,
    )
    if not isinstance(record, dict) or bool(record.get("stale", False)):
        raise SystemExit(1)
    desired = status.get("desired") if isinstance(status.get("desired"), dict) else {}
    stalled = (
        bool(desired.get("training_enabled", False))
        and desired.get("pending_release") is None
        and str(record.get("process_state", "")) == "stopped"
        and str(record.get("last_error", "")).startswith("ControlUnavailable:")
    )
    raise SystemExit(1 if stalled else 0)
except Exception:
    raise SystemExit(1)
PY
}

supervisor_control_healthy() {
    local attempt=0
    for attempt in 1 2 3; do
        supervisor_control_probe_once && return 0
        (( attempt < 3 )) && sleep 0.5
    done
    return 1
}

restart_unhealthy_supervisor() {
    local pid="$1"
    if [[ "$AUTOSTART_CHILD" != "1" ]] && have systemctl; then
        # Prevent the user-systemd watchdog from racing this deliberate repair.
        systemctl --user stop bees-training-worker.service >/dev/null 2>&1 || true
    fi

    echo "warning: [Bees remote] supervisor PID $pid is alive but authenticated learner control is not healthy; recycling it before bootstrap." >&2
    printf 'stop' > "$SHUTDOWN_REQUEST_FILE"
    local attempts=0
    while kill -0 "$pid" 2>/dev/null && (( attempts < 80 )); do
        sleep 0.25
        attempts=$((attempts + 1))
    done
    if ! kill -0 "$pid" 2>/dev/null; then
        rm -f "$SUPERVISOR_PID_FILE" "$SHUTDOWN_REQUEST_FILE"
        echo "[Bees remote] unhealthy supervisor stopped cleanly; continuing bootstrap."
        return 0
    fi

    echo "warning: [Bees remote] unhealthy supervisor did not stop cleanly within 20 seconds; forcing the stale remote supervisor to terminate." >&2
    kill -KILL "$pid" 2>/dev/null || true
    attempts=0
    while kill -0 "$pid" 2>/dev/null && (( attempts < 40 )); do
        sleep 0.25
        attempts=$((attempts + 1))
    done
    if kill -0 "$pid" 2>/dev/null; then
        echo "error: could not terminate unhealthy remote supervisor PID $pid." >&2
        return 1
    fi
    rm -f "$SUPERVISOR_PID_FILE" "$SHUTDOWN_REQUEST_FILE"
}
if [[ "$COMMAND" == "stop" ]]; then
    remove_remote_autostart
    PID="$(recorded_pid || true)"
    if [[ -z "$PID" ]] || ! pid_is_supervisor "$PID"; then
        rm -f "$SUPERVISOR_PID_FILE" "$SHUTDOWN_REQUEST_FILE"
        echo "[Bees remote] worker is not running."
        exit 0
    fi

    printf 'stop' > "$SHUTDOWN_REQUEST_FILE"
    echo "[Bees remote] stop requested for worker PID $PID; waiting for managed cleanup..."
    ATTEMPTS=0
    while kill -0 "$PID" 2>/dev/null && (( ATTEMPTS < 180 )); do
        sleep 0.25
        ATTEMPTS=$((ATTEMPTS + 1))
    done
    if kill -0 "$PID" 2>/dev/null; then
        echo "error: remote worker PID $PID did not stop within 45 seconds; it was not force-killed." >&2
        exit 1
    fi
    rm -f "$SUPERVISOR_PID_FILE" "$SHUTDOWN_REQUEST_FILE"
    echo "[Bees remote] worker stopped."
    exit 0
fi

# This file is consumed by the existing managed supervisor; the actor's separate
# worker-envs.target file is owned by the supervisor and must not be written here.
request_live_env_count() {
    local previous="" temporary
    if [[ -f "$MANUAL_ENVS_REQUEST_FILE" ]]; then
        IFS= read -r previous < "$MANUAL_ENVS_REQUEST_FILE" || true
    fi
    if [[ "$previous" == "$ENVS" ]]; then
        echo "[Bees remote] Unity environment target is already $ENVS; no change requested."
        return
    fi
    temporary="${MANUAL_ENVS_REQUEST_FILE}.tmp.${BASHPID}"
    printf '%s\n' "$ENVS" > "$temporary"
    mv -f "$temporary" "$MANUAL_ENVS_REQUEST_FILE"
    echo "[Bees remote] requested live Unity environment target $ENVS for supervisor PID $PID (no training restart)." | tee -a "$SUPERVISOR_LOG"
}

# Preserve reboot settings (including torch device, upload threads and diagnostics)
# when a live resize is requested without re-registering or restarting systemd.
update_autostart_env_count() {
    if [[ "$AUTOSTART_CHILD" == "1" || ! -f "$AUTOSTART_MONITOR" ]]; then
        return
    fi
    local temporary="${AUTOSTART_MONITOR}.tmp.${BASHPID}"
    sed "s/^ENVS=.*/ENVS=$ENVS/" "$AUTOSTART_MONITOR" > "$temporary"
    chmod 700 "$temporary"
    mv -f "$temporary" "$AUTOSTART_MONITOR"
}

PID="$(recorded_pid || true)"
if [[ -n "$PID" ]] && pid_is_supervisor "$PID"; then
    if [[ "$AUTOSTART_CHILD" == "1" ]]; then
        # Watchdog-invoked starts retain the existing unhealthy-supervisor repair.
        # Operator-invoked starts must never recycle a running training session.
        if supervisor_control_healthy; then
            exit 0
        fi
        restart_unhealthy_supervisor "$PID"
    else
        active_actors="$(supervisor_actor_count "$PID")"
        if (( ACTORS_SUPPLIED )) && [[ "$ACTORS" != "$active_actors" ]]; then
            echo "error: changing --actors from $active_actors to $ACTORS requires stopping and restarting this worker." >&2
            exit 2
        fi
        if [[ -n "$ENVS" ]] && (( ENVS < active_actors )); then
            echo "error: --envs=$ENVS is too small for the active $active_actors actors." >&2
            exit 2
        fi
        if [[ -n "$ENVS" && "${BEES_MANAGED_LAUNCHER_ADOPTION:-0}" != "1" ]]; then
            if supervisor_is_auto_tuned "$PID"; then
                echo "error: worker is running in --auto-envs mode; manual fixed-count resizing requires starting it in fixed mode." >&2
                exit 2
            fi
            request_live_env_count
            update_autostart_env_count
        else
            echo "[Bees remote] worker already running (PID $PID); leaving training unchanged."
        fi
        if (( TORCH_THREADS_SUPPLIED )); then
            echo "[Bees remote] note: --torch-threads only applies on the next worker launch; active threads unchanged." >&2
        fi
        if (( UPLOAD_WORKERS_SUPPLIED )); then
            echo "[Bees remote] note: upload thread count only changes on the next worker launch; active upload threads are unchanged." >&2
        fi
        exit 0
    fi
fi
rm -f "$SUPERVISOR_PID_FILE" "$SHUTDOWN_REQUEST_FILE"

# A fresh bootstrap is the one safe time to reclaim previously uploaded training
# logs. This must happen BEFORE the runtime ZIP download, which itself needs disk
# space. The existing-supervisor path exits above without touching active logs.
reclaim_stopped_worker_logs() {
    local python_bin="$INSTALL_ROOT/.venv/bin/python"
    if [[ ! -x "$python_bin" ]]; then
        if ! have python3; then
            echo "[Bees remote] no Python available for early log cleanup; skipping." >&2
            return
        fi
        python_bin="$(command -v python3)"
    fi
    "$python_bin" - "$INSTALL_ROOT" <<'PY'
import hashlib
import json
import re
import shutil
import sys
from pathlib import Path

managed = Path(sys.argv[1]) / "ManagedBuilds"
logs = managed / "logs"
if not logs.is_dir() or logs.is_symlink():
    raise SystemExit(0)

def read_state(name):
    try:
        value = json.loads((managed / name).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return value if isinstance(value, dict) else {}

control = read_state("control-state.json")
upload = read_state("log-upload-state.json")
valid_run = re.compile(r"[A-Za-z0-9_.-]+")
def run_id(value):
    return value if isinstance(value, str) and value not in (".", "..") and valid_run.fullmatch(value) else ""

current = run_id(control.get("run_id")) or run_id(upload.get("run_id"))
removed_count = removed_bytes = removed_runs = 0

# These are previous *runs*, not the session this supervisor is about to start.
# The managed training agent already removes them on launch, but waiting until
# then is too late if the runtime download itself fails for lack of disk space.
if current:
    for run in logs.iterdir():
        if run.name == current or not run.is_dir() or run.is_symlink():
            continue
        shutil.rmtree(run)
        removed_runs += 1

# Within the preserved run, remove only immutable files whose complete contents
# have already been acknowledged by Exeter and whose identity has not changed.
# Unacknowledged, changed, or oversized files remain for the next uploader pass.
uploaded_run = run_id(upload.get("run_id"))
entries = upload.get("files")
if upload.get("schema_version") == 1 and uploaded_run and isinstance(entries, dict):
    run_root = logs / uploaded_run
    for relative, entry in entries.items():
        if not isinstance(relative, str) or not isinstance(entry, dict):
            continue
        parts = relative.split("/")
        if any(p in ("", ".", "..") or "\\" in p for p in parts):
            continue
        target = run_root.joinpath(*parts)
        if target.is_symlink() or not target.is_file():
            continue
        try:
            target.resolve().relative_to(run_root.resolve())
            stat = target.stat()
            size = stat.st_size
            if size <= 0 or size > 64 * 1024 * 1024:
                continue
            if entry.get("position") != size or entry.get("mtime_ns") != stat.st_mtime_ns:
                continue
            if entry.get("identity") != [stat.st_dev, stat.st_ino]:
                continue
            anchor = entry.get("prefix_anchor")
            if not isinstance(anchor, list) or len(anchor) != 2 or anchor[0] != size:
                continue
            digest = hashlib.sha256(str(size).encode("ascii"))
            window = min(4096, size)
            offsets = sorted({0, max(0, size // 2 - window // 2), max(0, size - window)})
            with target.open("rb") as stream:
                for offset in offsets:
                    stream.seek(offset)
                    sample = stream.read(min(window, size - offset))
                    if not sample:
                        raise ValueError("incomplete log sample")
                    digest.update(offset.to_bytes(8, "little", signed=False))
                    digest.update(sample)
            if digest.hexdigest() != anchor[1]:
                continue
            target.unlink()
            removed_count += 1
            removed_bytes += size
        except (OSError, ValueError):
            continue
    if run_root.is_dir():
        # Empty actor-session directories are obsolete; remove without touching
        # any remaining unacknowledged files.
        for directory in sorted(
            (p for p in run_root.rglob("*") if p.is_dir() and not p.is_symlink()),
            key=lambda p: len(p.parts), reverse=True,
        ):
            try:
                directory.rmdir()
            except OSError:
                pass
print(
    f"[Bees remote] startup log cleanup: {removed_runs} old runs, "
    f"{removed_count} acknowledged files, {removed_bytes / 1048576:.1f} MiB reclaimed."
)
PY
}
reclaim_stopped_worker_logs
# A failed earlier download may have left a large abandoned temporary archive.
rm -f -- "$INSTALL_ROOT/Downloads/bees-remote-runtime.zip.tmp"

# A new supervisor uses the explicit startup count, or an implicit safe default.
# An old live-resize request must not override a fresh start with omitted --envs.
if [[ -n "$ENVS" ]]; then
    printf '%s\n' "$ENVS" > "$MANUAL_ENVS_REQUEST_FILE"
else
    rm -f "$MANUAL_ENVS_REQUEST_FILE"
fi

sudo_cmd() {
    if [[ "$(id -u)" -eq 0 ]]; then
        "$@"
    elif have sudo; then
        sudo "$@"
    else
        echo "error: root privileges are required to install a missing base utility, but sudo is unavailable." >&2
        return 1
    fi
}

install_system_tools() {
    if have apt-get; then
        sudo_cmd apt-get update
        sudo_cmd apt-get install -y curl ca-certificates coreutils
    elif have dnf; then
        sudo_cmd dnf install -y curl ca-certificates coreutils
    elif have yum; then
        sudo_cmd yum install -y curl ca-certificates coreutils
    elif have zypper; then
        sudo_cmd zypper --non-interactive install curl ca-certificates coreutils
    elif have pacman; then
        sudo_cmd pacman -Sy --noconfirm curl ca-certificates coreutils
    else
        echo "error: required base utilities are missing and no supported package manager was found." >&2
        return 1
    fi
}

if ! have base64 || ! have nohup || { ! have sha256sum && ! have shasum; } || { ! have curl && ! have wget; }; then
    echo "[Bees remote] installing missing base system prerequisites..."
    install_system_tools
fi
if ! have base64 || ! have nohup || { ! have sha256sum && ! have shasum; }; then
    echo "error: base64, nohup, and SHA-256 utilities are required." >&2
    exit 2
fi

echo "[Bees remote] Stage 1/5: preparing local worker files..."
RUNTIME_ROOT="$INSTALL_ROOT/Runtime"
SECRETS_ROOT="$INSTALL_ROOT/Secrets"
DOWNLOADS_ROOT="$INSTALL_ROOT/Downloads"
VENV_ROOT="$INSTALL_ROOT/.venv"
TAILNET_ROOT="$INSTALL_ROOT/Tailnet"
TAILNET_STATE="$TAILNET_ROOT/State"
mkdir -p "$RUNTIME_ROOT" "$SECRETS_ROOT" "$DOWNLOADS_ROOT" "$TAILNET_ROOT" "$TAILNET_STATE" "$LOGS_ROOT"

hash_file() {
    if have sha256sum; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
BUNDLED_BRIDGE_PATH="$SCRIPT_DIR/$BUNDLED_TAILNET_BRIDGE"
if [[ ! -f "$BUNDLED_BRIDGE_PATH" ]]; then
    echo "error: bundled tailnet runtime is missing: $BUNDLED_BRIDGE_PATH" >&2
    echo "Copy the generated Linux remote bundle files together." >&2
    exit 2
fi
if [[ "$(hash_file "$BUNDLED_BRIDGE_PATH")" != "$TAILNET_BRIDGE_SHA256" ]]; then
    echo "error: bundled tailnet runtime failed SHA-256 verification." >&2
    exit 2
fi

TAILNET_BRIDGE="$TAILNET_ROOT/bees-tailnet-bridge"
WRITE_BRIDGE=1
if [[ -f "$TAILNET_BRIDGE" ]] && [[ "$(hash_file "$TAILNET_BRIDGE")" == "$TAILNET_BRIDGE_SHA256" ]]; then
    WRITE_BRIDGE=0
fi
if (( WRITE_BRIDGE )); then
    echo "[Bees remote] installing bundled private-network runtime..."
    cp "$BUNDLED_BRIDGE_PATH" "$TAILNET_BRIDGE"
    chmod 700 "$TAILNET_BRIDGE"
fi
if [[ "$(hash_file "$TAILNET_BRIDGE")" != "$TAILNET_BRIDGE_SHA256" ]]; then
    echo "error: installed tailnet runtime failed SHA-256 verification." >&2
    exit 2
fi

BOOTSTRAP_TOKEN_FILE="$TAILNET_ROOT/bootstrap.token"
printf '%s' "$BOOTSTRAP_TOKEN" > "$BOOTSTRAP_TOKEN_FILE"
chmod 600 "$BOOTSTRAP_TOKEN_FILE"

HOST_PART="$(hostname 2>/dev/null || printf 'linux')"
HOST_PART="${HOST_PART//[^A-Za-z0-9-]/-}"
HOST_PART="${HOST_PART,,}"
WORKER_HOSTNAME="bees-worker-$HOST_PART"

echo "[Bees remote] Stage 2/5: checking private-network identity..."
echo "[Bees remote] on first use, open the Tailscale login URL printed below; no VPN installation is required."
"$TAILNET_BRIDGE" auth --state "$TAILNET_STATE" --hostname "$WORKER_HOSTNAME"

RUNTIME_ZIP="$DOWNLOADS_ROOT/bees-remote-runtime.zip"
WORKER_TOKEN="$SECRETS_ROOT/training-worker.token"
WAN_TOKEN="$SECRETS_ROOT/wan.token"
echo "[Bees remote] Stage 3/5: fetching the current Bees worker runtime over the private tailnet..."
"$TAILNET_BRIDGE" fetch     --state "$TAILNET_STATE"     --hostname "$WORKER_HOSTNAME"     --target "$TAILNET_LEARNER:$TAILNET_BOOTSTRAP_PORT"     --token-file "$BOOTSTRAP_TOKEN_FILE"     --runtime-out "$RUNTIME_ZIP"     --worker-token-out "$WORKER_TOKEN"     --wan-token-out "$WAN_TOKEN"
chmod 600 "$WORKER_TOKEN" "$WAN_TOKEN"

echo "[Bees remote] Stage 4/5: preparing Python 3.10 worker environment..."
UV_BIN=""
if have uv; then
    UV_BIN="$(command -v uv)"
elif [[ -x "$HOME/.local/bin/uv" ]]; then
    UV_BIN="$HOME/.local/bin/uv"
else
    echo "[Bees remote] installing uv for an isolated Python 3.10 runtime..."
    if have curl; then
        curl -LsSf https://astral.sh/uv/install.sh | sh
    else
        wget -qO- https://astral.sh/uv/install.sh | sh
    fi
    if [[ -x "$HOME/.local/bin/uv" ]]; then
        UV_BIN="$HOME/.local/bin/uv"
    elif have uv; then
        UV_BIN="$(command -v uv)"
    else
        echo "error: uv installation completed but the executable could not be located." >&2
        exit 2
    fi
fi

echo "[Bees remote] ensuring Python 3.10 environment at $VENV_ROOT"
"$UV_BIN" python install 3.10
if [[ -x "$VENV_ROOT/bin/python" ]] && ! "$VENV_ROOT/bin/python" -c 'import sys; assert sys.version_info[:2] == (3, 10)' >/dev/null 2>&1; then
    rm -rf "$VENV_ROOT"
fi
if [[ ! -x "$VENV_ROOT/bin/python" ]]; then
    "$UV_BIN" venv --python 3.10 "$VENV_ROOT"
fi
VENV_PYTHON="$VENV_ROOT/bin/python"

rm -rf "$RUNTIME_ROOT"
mkdir -p "$RUNTIME_ROOT"
"$VENV_PYTHON" -m zipfile -e "$RUNTIME_ZIP" "$RUNTIME_ROOT"

REQUIREMENTS="$RUNTIME_ROOT/bees_remote_requirements.txt"
REQUIREMENTS_HASH="$("$VENV_PYTHON" - "$REQUIREMENTS" <<'PY'
import hashlib
import pathlib
import sys
print(hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest())
PY
)"
REQUIREMENTS_STAMP="$VENV_ROOT/bees-requirements.sha256"
CURRENT_STAMP=""
if [[ -f "$REQUIREMENTS_STAMP" ]]; then
    CURRENT_STAMP="$(tr -d '\r\n' < "$REQUIREMENTS_STAMP")"
fi
DEPENDENCIES_OK=0
if "$VENV_PYTHON" -c 'import pkg_resources, mlagents, torch, numpy, zstandard, lz4.frame' >/dev/null 2>&1; then
    DEPENDENCIES_OK=1
fi
if [[ "$CURRENT_STAMP" != "$REQUIREMENTS_HASH" || "$DEPENDENCIES_OK" -ne 1 ]]; then
    echo "[Bees remote] installing/updating Python dependencies..."
    "$UV_BIN" pip install --python "$VENV_PYTHON" -r "$REQUIREMENTS"
    if ! "$VENV_PYTHON" -c 'import pkg_resources, mlagents, torch, numpy, zstandard, lz4.frame' >/dev/null 2>&1; then
        echo "error: remote Python dependency validation failed after installation." >&2
        exit 2
    fi
    printf '%s' "$REQUIREMENTS_HASH" > "$REQUIREMENTS_STAMP"
fi

WORKER="$RUNTIME_ROOT/bees_managed_remote_worker.py"
WORKER_ARGS=(
    "$WORKER"
    --tailnet-bridge "$TAILNET_BRIDGE"
    --tailnet-state "$TAILNET_STATE"
    --tailnet-hostname "$WORKER_HOSTNAME"
    --tailnet-target "$TAILNET_LEARNER"
    --control-port "$CONTROL_PORT"
    --bootstrap-port "$TAILNET_BOOTSTRAP_PORT"
    --broker-port "$BROKER_PORT"
    --gameplay-port "$GAMEPLAY_PORT"
    --install-root "$INSTALL_ROOT"
    --runtime-archive "$RUNTIME_ZIP"
    --launcher-path "$BEES_REMOTE_LAUNCHER_PATH"
    --bootstrap-token-file "$BOOTSTRAP_TOKEN_FILE"
    --worker-token-file "$WORKER_TOKEN"
    --wan-token-file "$WAN_TOKEN"
    --torch-device "$TORCH_DEVICE"
    --upload-workers "$UPLOAD_WORKERS"
    --actors "$ACTORS"
)
if [[ -n "$TORCH_THREADS" ]]; then
    WORKER_ARGS+=(--torch-threads "$TORCH_THREADS")
fi
if [[ -n "$ENVS" ]]; then
    WORKER_ARGS+=(--envs "$ENVS")
fi
if (( AUTO_ENVS )); then
    WORKER_ARGS+=(--auto-envs)
fi
if (( NO_AUTOSTART )); then
    WORKER_ARGS+=(--no-autostart)
fi
if (( NO_DIAGNOSTICS )); then
    export BEES_WAN_DIAGNOSTICS=0
fi

echo
echo "[Bees remote] Stage 5/5: starting managed training worker in the background..."
if (( AUTO_ENVS )); then
    echo "[Bees remote] starting worker with explicit environment auto-optimization."
elif [[ -n "$ENVS" ]]; then
    echo "[Bees remote] starting worker with $ENVS environments."
else
    echo "[Bees remote] starting worker with a fixed CPU/RAM-derived startup count (no auto-resizing)."
fi
rm -f "$SHUTDOWN_REQUEST_FILE"
nohup "$VENV_PYTHON" -u "${WORKER_ARGS[@]}" >>"$SUPERVISOR_LOG" 2>&1 </dev/null &
WORKER_PID=$!
printf '%s' "$WORKER_PID" > "$SUPERVISOR_PID_FILE"
sleep 0.75
if ! kill -0 "$WORKER_PID" 2>/dev/null; then
    rm -f "$SUPERVISOR_PID_FILE"
    echo "error: remote worker exited during background startup. Check $SUPERVISOR_LOG." >&2
    exit 1
fi
install_remote_autostart
echo "[Bees remote] worker started in the background (PID $WORKER_PID)."
echo "[Bees remote] log: $SUPERVISOR_LOG"
echo "[Bees remote] close this shell freely; use 'bash bees-remote-worker.sh stop' to stop the worker."
exit 0
