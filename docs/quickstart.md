# Quickstart

This walks through a single-node install on an x86_64 Linux machine with KVM and Nix: from a fresh clone to a streamed reply from `sf run` and the web UI in a browser. The commands below use the default project, `default`, and OpenRouter as the example model provider. Any OpenAI-compatible endpoint works the same way, and providers of kind `anthropic` are also supported through the gateway's Anthropic Messages API.

The server and node each run in the foreground, so you will need three terminals: one for `sf server run`, one for `sf-node`, and one for the `sf` client commands. In every new terminal, enter the development shell and put the built binaries on `PATH`:

```sh
nix develop
export PATH="$PWD/target/debug:$PATH"
```

## 1. Build and start Postgres

Inside `nix develop`, from the repository root:

```sh
cargo build --workspace
scripts/dev-db start
```

`scripts/dev-db start` starts a development Postgres on the Unix socket `/tmp/sf-pg` and prints its URL, `postgres:///sf?host=/tmp/sf-pg`. Export it for the `sf server` commands:

```sh
export SF_DATABASE_URL="postgres:///sf?host=/tmp/sf-pg"
```

The development shell includes `firecracker`, `resize2fs`, `e2fsck` and `mkfs.ext4`.

## 2. Build the guest image

Still in the first terminal:

```sh
scripts/build-guest-image
```

This builds the guest kernel with `nix build .#guest-kernel` from Firecracker's CI Linux 6.1 config with FUSE enabled (`nix/guest-kernel`) and copies the uncompressed `vmlinux` to `.sf/guest/vmlinux`, then builds `.sf/guest/rootfs.ext4` with the `sf-guest` agent and a development toolchain, plus `.sf/guest/agent.ext4`, a read-only Nix store image carrying OpenCode. It needs network access the first time to fetch Nix packages and kernel sources, and only runs on x86_64. Rebuild it whenever `sf-guest` or the kernel derivation changes; a stamp file `.sf/guest/vmlinux.stamp` records the kernel store path.

## 3. Set up and run the control plane

Generate an instance secret and keep it: the same 64-hex-character key must be used by `sf server run` and `sf server add-provider`, and provider credentials stored with it cannot be decrypted with another key.

```sh
export SF_SECRET_KEY="$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
```

Bootstrap the first instance admin, the `default` org, the `default` project, an API key and a 24-hour node join token:

```sh
sf server bootstrap --admin-email admin@example.com
```

The API key and join token are printed once. Save them; the node and client terminals below need them.

Store a provider credential. The key is read from the named environment variable, not from the command line:

```sh
export OPENROUTER_API_KEY="sk-example"  # replace with your provider's API key
sf server add-provider \
  --name openrouter \
  --kind openai-compatible \
  --base-url https://openrouter.ai/api/v1 \
  --org default \
  --api-key-env OPENROUTER_API_KEY
```

Providers belong to the instance. `--org default` gives only that organisation access, and its credit balance is not checked. Omit `--org` to share the provider with every organisation; usage is then charged to each organisation's prepaid credit, so add some with `sf server grant-credit --org default --dollars 10`. An instance admin can change access later under Settings → Instance → Model providers.

Set the model price used to turn token counts into cost. Use the model name the provider knows and its current prices in US dollars per million tokens; the values below are examples:

```sh
sf server set-price \
  --kind openai-compatible \
  --model deepseek/deepseek-v4.1-flash-1214 \
  --input 0.30 \
  --cached-input 0.006 \
  --output 1.20
```

Start the control plane and serve the built web UI from `web/dist`:

```sh
sf server run --listen 127.0.0.1:8080 --web-dir web/dist
```

Leave this running. `SF_DATABASE_URL` and `SF_SECRET_KEY` are read from the environment; `--public-url` defaults to `http://<listen>`. If `web/dist` has not been built yet, build it in step 6; the server serves it as soon as it exists.

## 4. Run a node

In the second terminal, enter `nix develop` and set `PATH` as above, then start the node with the Firecracker backend:

```sh
export SF_JOIN_TOKEN="..."  # the join token printed by sf server bootstrap
sf-node \
  --url ws://127.0.0.1:8080/v1/node/connect \
  --join-token "$SF_JOIN_TOKEN" \
  --state-dir /tmp/sf-node \
  --kernel .sf/guest/vmlinux \
  --rootfs .sf/guest/rootfs.ext4 \
  --agent-image .sf/guest/agent.ext4
```

Keep `--state-dir` short: Firecracker's API and vsock Unix sockets live under `<state-dir>/vms/<computer-id>/`, and Unix socket paths have a length limit of about 108 bytes. The first run redeems the single-use join token and saves the node identity in `/tmp/sf-node/identity.json`. Later runs can omit `--join-token` and reuse that identity.

Leave this running too.

## 5. Run a session and manage it

In the third terminal, enter `nix develop` and set `PATH` as above, then save the client configuration with `sf login`. It checks the API key and writes the config file:

```sh
export SF_API_KEY="sf_..."  # the API key printed by sf server bootstrap
sf login --url http://127.0.0.1:8080 --api-key "$SF_API_KEY" --project default
```

Run a prompt. `--model` takes `<provider-name>/<model>`, matching the provider name and model price set above:

```sh
sf run --model openrouter/deepseek/deepseek-v4.1-flash-1214 --max-cost 0.50 "Say hello and list the files in /workspace."
```

The reply streams to standard output. The cost summary and the session id are written to standard error. `sf run` exits 0 when the run finishes normally, 2 when it ends for another reason (including `budget_exhausted`), and 130 if you press Ctrl-C twice.

Use `--keep` to leave the session open for more prompts after the run:

```sh
sf run --keep --model openrouter/deepseek/deepseek-v4.1-flash-1214 "List the files in /workspace."
```

Then use the session id printed on standard error:

```sh
sf sessions prompt ses_... "Run the tests."
sf sessions logs ses_... --follow
sf sessions cancel ses_...
```

`--max-cost` sets a session spend cap in US dollars. When the cap is reached, or when the org has no credit and no model provider of its own, the run stops with `stop_reason: budget_exhausted`; `sf run` prints the reason and exits 2.

List and inspect sessions:

```sh
sf sessions list
sf sessions show ses_...
sf sessions logs ses_...
```

Approval requests appear in the stream with the `sf sessions approve` and `sf sessions deny` commands to answer them.

Computers can be managed directly:

```sh
sf computers list
sf computers show cmp_...
sf computers create --vcpus 2 --memory-mib 1024 --disk-gib 10 --name dev --persistent
sf computers stop cmp_... --mode pause
sf computers start cmp_...
sf computers rm cmp_...
sf computers ls cmp_...:/workspace
sf computers cp ./local.txt cmp_...:/workspace/local.txt
sf computers cp cmp_...:/workspace/local.txt ./downloaded.txt
```

`sf computers stop` defaults to `--mode shutdown`; the other modes are `pause`, `suspend` and `kill`. Without `--persistent`, a computer is ephemeral.

## 6. Build the web UI and sign in

In the third terminal, from the repository root:

```sh
cd web
pnpm install
pnpm build
cd ..
```

`pnpm build` writes `web/dist`. The server started with `--web-dir web/dist` serves it immediately. Open <http://127.0.0.1:8080/> in a browser, paste the API key printed by `sf server bootstrap` into the **API key** field and sign in. The UI lists projects, sessions and computers; a session page streams events.

### Voice dictation (optional)

To use dictation in the web UI, download the speech model files once at setup time. The download is about 660 MB:

```sh
sf server voice-model fetch
```

The files are installed under `.sf/data/voice/` (or the directory named by `--voice-model-dir` / `SF_VOICE_MODEL_DIR`). Once they are present, the microphone appears in the composer when dictation is enabled.

## Troubleshooting

- **`/dev/kvm` permission denied.** Firecracker needs read and write access to `/dev/kvm`. Check with `ls -l /dev/kvm`. If your user is not allowed to use it, add the user to the `kvm` group (or otherwise grant access), then start a new login session and retry `sf-node`.
- **Node rejected: join token already used or expired.** Join tokens are single-use and expire after `--ttl-hours` (24 hours by default). Issue a new one with `sf server create-join-token --pool default` and start `sf-node` with it. If `/tmp/sf-node/identity.json` exists, remove the state directory or use a new one so the node registers again with the new token.
- **Guest image changes have no effect.** `sf-guest` is copied into `.sf/guest/rootfs.ext4` at image build time. After changing `crates/sf-guest`, run `scripts/build-guest-image` again and restart `sf-node`; existing computers keep using the old image, while new computers boot the rebuilt one. Pass the rebuilt `.sf/guest/agent.ext4` with `--agent-image` so every computer gets OpenCode.
- **`budget_exhausted`.** The run stopped because the session reached its `--max-cost` cap, or because the org has no prepaid credit and no enabled model provider of its own. Raise the cap, add credit with `sf server grant-credit --org default --dollars 10`, or give the org access to a provider by name (`sf server add-provider --org default`, or Settings → Instance → Model providers). Check that the model price was set with `sf server set-price`; an unset price records zero cost.
- **Firecracker fails with a Unix socket path error.** Shorten `--state-dir` for `sf-node`; paths under a long directory can exceed the Unix socket length limit.
- **A model call is refused with `permission_error`.** The gateway forwards an OpenAI Chat Completions request only to providers of kind `openai` or `openai-compatible`, and an Anthropic Messages request only to providers of kind `anthropic`. The control plane selects the endpoint from the provider behind the session's model, so check that the provider is enabled and the model is `<provider-name>/<model>`.
