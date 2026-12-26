#!/usr/bin/env bash
set -euo pipefail
umask 077

root="$(cd "$(dirname "$0")/../.." && pwd)"
e2e_dir="${SF_E2E_DIR:-/tmp/sfn-e2e}"
env_file="$e2e_dir/stack.env"
pid_file="$e2e_dir/pids"
skip_file="$e2e_dir/skip"
log_dir="$e2e_dir/logs"
node_bin="$root/target/debug/sf-node"
sf_bin="$root/target/debug/sf"
kernel="$root/.sf/guest/vmlinux"
rootfs="$root/.sf/guest/rootfs.ext4"
web_dist="$root/web/dist"

ensure_e2e_dir() {
  if [ -L "$e2e_dir" ] || { [ -e "$e2e_dir" ] && [ ! -d "$e2e_dir" ]; }; then
    echo "$e2e_dir is not a directory" >&2
    exit 1
  fi
  if [ -d "$e2e_dir" ] && [ ! -O "$e2e_dir" ]; then
    echo "$e2e_dir is not owned by the current user" >&2
    exit 1
  fi
  mkdir -p "$e2e_dir"
  chmod 0700 "$e2e_dir"
}

kill_state_firecrackers() {
  local state_dir="${1:-}"
  [ -n "$state_dir" ] || return 0
  local proc comm cmdline
  for proc in /proc/[0-9]*; do
    [ -r "$proc/comm" ] || continue
    comm="$(cat "$proc/comm" 2>/dev/null || true)"
    [ "$comm" = "firecracker" ] || continue
    cmdline="$(tr '\0' ' ' < "$proc/cmdline" 2>/dev/null || true)"
    case "$cmdline" in
      *"$state_dir"*) kill -KILL "${proc#/proc/}" 2>/dev/null || true ;;
    esac
  done
}

wait_for_pids_exit() {
  local loops="${1:-}"
  local alive pid
  for _ in $(seq 1 "$loops"); do
    alive=0
    while IFS=' ' read -r name pid; do
      [ -n "${pid:-}" ] || continue
      if kill -0 "$pid" 2>/dev/null; then
        alive=1
      fi
    done < "$pid_file"
    [ "$alive" -eq 0 ] && return 0
    sleep 0.1
  done
}

stop_stack() {
  ensure_e2e_dir
  local run_dir="" e2e_db=""
  if [ -f "$env_file" ] && [ ! -L "$env_file" ] && [ -O "$env_file" ]; then
    local key value
    while IFS='=' read -r key value; do
      case "$key" in
        SF_E2E_RUN_DIR) run_dir="$value" ;;
        SF_E2E_DB) e2e_db="$value" ;;
      esac
    done < "$env_file"
  fi
  if [ -f "$pid_file" ]; then
    while IFS=' ' read -r name pid; do
      [ -n "${pid:-}" ] || continue
      if kill -0 "$pid" 2>/dev/null; then
        kill -TERM "$pid" 2>/dev/null || true
      fi
    done < "$pid_file"
    wait_for_pids_exit 100
    while IFS=' ' read -r name pid; do
      [ -n "${pid:-}" ] || continue
      if kill -0 "$pid" 2>/dev/null; then
        kill -KILL "$pid" 2>/dev/null || true
      fi
    done < "$pid_file"
    wait_for_pids_exit 20
    rm -f "$pid_file"
  fi
  if [[ "$run_dir" =~ ^"$e2e_dir"/run-[A-Za-z0-9._-]+$ ]]; then
    kill_state_firecrackers "$run_dir/node"
  else
    run_dir=""
  fi
  if [ -f "$env_file" ]; then
    if [ -n "$e2e_db" ]; then
      dropdb -h /tmp/sf-test-pg --if-exists --force "$e2e_db" >/dev/null 2>&1 || true
    fi
    if [ -n "$run_dir" ]; then
      rm -rf -- "$run_dir"
    fi
    rm -f "$env_file"
  fi
  rm -f "$skip_file"
}

pick_port() {
  local exclude="${1:-}"
  local port
  for port in $(seq 19400 19499); do
    [ "$port" = "$exclude" ] && continue
    if ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
      echo "$port"
      return 0
    fi
  done
  echo "no free port in 19400-19499" >&2
  return 1
}

wait_for_http() {
  local url="$1"
  local pid="$2"
  local label="$3"
  for _ in $(seq 1 300); do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "$label exited before becoming ready; see $log_dir/$label.log" >&2
      return 1
    fi
    if curl -fsS "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "timed out waiting for $label at $url; see $log_dir/$label.log" >&2
  return 1
}

wait_for_log() {
  local file="$1"
  local pattern="$2"
  local pid="$3"
  local label="$4"
  for _ in $(seq 1 300); do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "$label exited before becoming ready; see $log_dir/$label.log" >&2
      return 1
    fi
    if [ -f "$file" ] && grep -q "$pattern" "$file"; then
      return 0
    fi
    sleep 0.1
  done
  echo "timed out waiting for $label ($pattern); see $log_dir/$label.log" >&2
  return 1
}

start_stack() {
  ensure_e2e_dir
  rm -f "$skip_file" "$env_file"
  stop_stack
  rm -rf "$log_dir"
  mkdir -p "$log_dir"

  if [ ! -c /dev/kvm ] || [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
    echo "/dev/kvm is not usable; skipping end-to-end browser tests" > "$skip_file"
    exit 42
  fi
  if [ ! -f "$kernel" ] || [ ! -f "$rootfs" ]; then
    echo "guest image is missing (run scripts/build-guest-image); skipping end-to-end browser tests" > "$skip_file"
    exit 42
  fi
  if [ ! -x "$sf_bin" ] || [ ! -x "$node_bin" ]; then
    echo "sf or sf-node is not built; run cargo build -p sf-cli -p sf-node" >&2
    return 1
  fi
  if [ ! -f "$web_dist/index.html" ]; then
    echo "web/dist is missing; run pnpm build" >&2
    return 1
  fi
  if [ ! -S /tmp/sf-test-pg/.s.PGSQL.5432 ]; then
    echo "Postgres is not running on /tmp/sf-test-pg; run scripts/test-db start" >&2
    return 1
  fi

  local server_port fake_port
  server_port="$(pick_port)"
  fake_port="$(pick_port "$server_port")"

  local run_id="$$_$(date +%s)"
  local db="sf_e2e_${run_id}"
  local run_dir="$e2e_dir/run-${run_id}"
  mkdir -p "$run_dir/data" "$run_dir/node"
  local database_url="postgres:///$db?host=/tmp/sf-test-pg"
  local secret
  secret="$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
  local email="admin@example.com"
  local password="e2e-password-115"

  createdb -h /tmp/sf-test-pg "$db"

  local fake_pid="" server_pid="" node_pid=""
  cleanup_on_error() {
    [ -n "$fake_pid" ] && kill -TERM "$fake_pid" 2>/dev/null || true
    [ -n "$server_pid" ] && kill -TERM "$server_pid" 2>/dev/null || true
    [ -n "$node_pid" ] && kill -TERM "$node_pid" 2>/dev/null || true
    kill_state_firecrackers "$run_dir/node"
    dropdb -h /tmp/sf-test-pg --if-exists --force "$db" >/dev/null 2>&1 || true
    rm -rf "$run_dir"
  }

  FAKE_PROVIDER_PORT="$fake_port" \
  FAKE_PROVIDER_LOG="$log_dir/fake-provider-requests.jsonl" \
    nohup node "$root/web/e2e/fake-provider.mjs" >"$log_dir/fake-provider.log" 2>&1 </dev/null &
  fake_pid=$!
  if ! wait_for_http "http://127.0.0.1:$fake_port/healthz" "$fake_pid" fake-provider; then
    cleanup_on_error
    return 1
  fi

  export PATH="$root/target/debug:$PATH"
  export SF_DATABASE_URL="$database_url"
  export SF_SECRET_KEY="$secret"

  local bootstrap
  if ! bootstrap="$("$sf_bin" server bootstrap --admin-email "$email" 2>"$log_dir/bootstrap.err")"; then
    cat "$log_dir/bootstrap.err" >&2
    cleanup_on_error
    return 1
  fi
  local api_key join_token
  api_key="$(printf '%s\n' "$bootstrap" | awk '/^api key:/ {print $3}')"
  join_token="$(printf '%s\n' "$bootstrap" | awk '/^join token:/ {print $3}')"
  if [ -z "$api_key" ] || [ -z "$join_token" ]; then
    echo "failed to parse bootstrap output: $bootstrap" >&2
    cleanup_on_error
    return 1
  fi

  SF_E2E_PASSWORD="$password" "$sf_bin" server set-password \
    --email "$email" --password-env SF_E2E_PASSWORD >/dev/null 2>>"$log_dir/setup.err"
  "$sf_bin" server set-price \
    --kind openai-compatible --model fake-model \
    --input 1000 --cached-input 0 --output 1000 >/dev/null 2>>"$log_dir/setup.err"

  nohup "$sf_bin" server run \
    --listen "127.0.0.1:$server_port" \
    --data-dir "$run_dir/data" \
    --web-dir "$web_dist" \
    --allow-private-providers \
    >"$log_dir/server.log" 2>&1 </dev/null &
  server_pid=$!
  if ! wait_for_http "http://127.0.0.1:$server_port/healthz" "$server_pid" server; then
    cleanup_on_error
    return 1
  fi

  nohup "$node_bin" \
    --url "ws://127.0.0.1:$server_port/v1/node/connect" \
    --join-token "$join_token" \
    --state-dir "$run_dir/node" \
    --vcpus 64 \
    --memory-mib 65536 \
    --disk-gib 2000 \
    --kernel "$kernel" \
    --rootfs "$rootfs" \
    --agent-image "$(dirname "$rootfs")/agent.ext4" \
    --guest-bin "$(dirname "$rootfs")/sf-guest" \
    --stop-computers-on-exit \
    >"$log_dir/node.log" 2>&1 </dev/null &
  node_pid=$!
  if ! wait_for_log "$log_dir/node.log" "node link connected" "$node_pid" node; then
    cleanup_on_error
    return 1
  fi

  {
    echo "fake $fake_pid"
    echo "server $server_pid"
    echo "node $node_pid"
  } > "$pid_file"

  cat > "$env_file" <<ENV
SF_E2E_BASE_URL=http://127.0.0.1:$server_port
SF_E2E_API_KEY=$api_key
SF_E2E_EMAIL=$email
SF_E2E_PASSWORD=$password
SF_E2E_MODEL=fake/fake-model
SF_E2E_FAKE_URL=http://127.0.0.1:$fake_port
SF_E2E_DB=$db
SF_E2E_LOG_DIR=$log_dir
SF_E2E_RUN_DIR=$run_dir
ENV
  echo "e2e stack ready on http://127.0.0.1:$server_port"
}

case "${1:-}" in
  start)
    start_stack
    ;;
  stop)
    stop_stack
    ;;
  *)
    echo "usage: $0 start|stop" >&2
    exit 2
    ;;
esac
