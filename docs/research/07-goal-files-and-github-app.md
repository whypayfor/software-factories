# Goal files and the GitHub App

Concrete designs for decisions 33 and 34. Each question has one recommendation, the runner-up in two sentences, and a build order.

## What the code allows today

- **Guest kernel** (Firecracker CI 6.1.155, config embedded): `VIRTIO_BLK`, `OVERLAY_FS`, `NFS_V4` and `VSOCKETS` are built in; **`FUSE_FS`, `NET_9P` and `NFS_V3` are not set**. Firecracker has no virtio-fs and has declined it ([firecracker#1180](https://github.com/firecracker-microvm/firecracker/issues/1180)).
- **`sf-guest`** is static **glibc** (`+crt-static`), not musl as architecture.md says, and runs as root.
- **`BlobStore`** has whole-object `put`/`get`/`delete` only; `FsBlobStore` is the sole implementation and the server does not use it yet.
- **Vsock:** the node listens per VM for guest-initiated ports 53 and 54 (`sf-firecracker/src/backend.rs:329`), so a connection identifies its computer.
- **Secrets:** `SecretInjection::Header { header, prefix }` or `BasicAuth { username }`; the node sorts rules by name and the first host match wins. User secret names are `[A-Z_][A-Z0-9_]*`.

## Question 1: goal files

### Recommendation

**A FUSE mount in the guest, served by `sf-guest`, with whole-file, close-to-open semantics. Metadata lives in Postgres and content is stored as immutable objects in the `BlobStore`. Only the control plane holds S3 credentials, and nodes fetch and upload bytes through short-lived presigned URLs.**

```text
agent ─syscalls─► /goal (FUSE, sf-guest) ─vsock 55─► sf-node ─HTTPS─► control plane ─► Postgres (paths, versions)
                   staging files on the                chunk cache         │
                   computer's own disk                 (immutable objects) └─ 307 → presigned S3 URL (bytes)
```

**What the guest sees.** A real mount at `/goal` from `fuser` inside `sf-guest`. This needs `CONFIG_FUSE_FS=y`, so we build our own kernel: Firecracker's `microvm-kernel-ci-x86_64-6.1.config` plus that option, in Nix. As root, `fuser` mounts with a direct `mount(2)`, with no libfuse or `fusermount` (`fuse_mount_sys` in fuser 0.20.0's `src/mnt/fuse_pure.rs`). Use the synchronous `Filesystem` trait on fuser's thread, bridged to tokio by a bounded channel; the async adapter is still `experimental`. The guest maps inodes to paths and speaks a path-based protocol on a new guest-initiated `GOAL_FILES_VSOCK_PORT = 55`; the node forwards over HTTPS to the control plane.

**Data and credentials.** Postgres holds the names (path, kind, size, version, object id, mode, mtime), so rename, `mkdir` and listing are SQL statements. Content is immutable objects at `goals/{goal_id}/objects/{object_id}`. Only the control plane holds S3 credentials; a node gets 5-minute presigned GET/PUT URLs, only for goals whose computers it hosts, so nodes in an org's private pool never see the bucket keys. With `FsBlobStore` the same routes stream bytes instead of redirecting.

**Consistency model.** This is what agents are told.

- New contents become visible to others when the writer **closes** (or `fsync`s) the file, never part-way. A reader sees the version current when it **opened** the file.
- `create()` commits an empty file at once, so `O_CREAT|O_EXCL` is atomic across computers and claim files work.
- With concurrent writers to one path the **last close wins**; nothing merges. Write your own files (`/goal/<task>/…`) rather than edit shared ones.
- File and directory renames are atomic (one transaction).
- Listings and attributes may be 1 s stale; `open()` always revalidates.

**How operations behave.**

| Case | Behaviour |
|---|---|
| Write | Staged in a local file in the guest. Opening without `O_TRUNC` first copies the current version in, so random writes and appends work. On `flush`/`fsync` the guest streams the staged file to the node, which uploads it and commits it. `close()` returns the error if the commit fails. |
| Partial write | Never visible. A crash before close loses the write. An uploaded but uncommitted object is garbage-collected after 24 h. |
| Large file | Reads fetch 8 MiB ranged chunks with read-ahead, so reading the head of a 4 GiB file does not download it all. Changing one byte re-uploads the whole file. Files are capped at **5 GiB**, the S3 single-PUT limit, so there is no multipart. |
| Many small files | Each file costs 2 to 3 round trips to the control plane, about 20 to 50 ms. Fine for hundreds of files, not tens of thousands. |
| Not supported | Hard links, symlinks, xattrs and `flock`/`fcntl` locks (`ENOTSUP`); `chown` (ignored); `chmod` keeps only the executable bit; `utimes` (ignored, mtime is the commit time). |

**A git checkout must not live in `/goal`.** Git writes thousands of small files, rewrites `index` constantly, assumes single-machine lock files, and two computers on one tree would corrupt it. Code moves as pushed branches; `/goal` holds reports, data, artifacts, patches and tarballs. Say so in the goal's standing instructions and back it with the file-count limit.

**Node cache.** Chunks keyed `(object_id, chunk_index)` on node disk, LRU at a fixed size, shared by all computers on the node; immutable objects need no invalidation. No metadata cache. Superseded objects are deleted **1 h** after release so open readers can finish.

**Web UI.** It lists from Postgres and reads through the API (stream, or redirect to a presigned GET). UI uploads use the same commit path.

**Quotas.** These are goal limits, next to agents and spend: total bytes (default 10 GiB) and entries (default 50,000). The control plane checks both when an upload starts (declared size) and at commit, and the guest gets `EDQUOT`.

**Audit.** One event per change: `goal_file.written` (path, size, version), `goal_file.deleted`, `goal_file.renamed`; `goal_file.downloaded` only for people downloading through the API. Agent reads are not recorded. `sf-guest` attributes a write to a session by walking the caller's parent pids to the agent it launched; the guest is untrusted, so the server accepts only a session running on that computer and otherwise records the computer.

**Restarts.** If `sf-node` restarts, the guest reconnects to port 55 with backoff; FUSE calls wait up to 30 s, then return `EIO`, and staged writes on the guest's disk are retried. If the control plane restarts, commits are idempotent on `upload_id`, so a retry returns the same version. A snapshot restored on another node resets vsock; the guest reconnects and its staging files are in the snapshot.

### Proto, trait and schema changes

`sf-proto`: add `GOAL_FILES_VSOCK_PORT`, a new `goal_files` module and one `Command`.

```rust
pub enum GoalFileRequest {            // guest → node, each with a request id
    Stat { path: String },
    List { path: String },
    Open { path: String },                                   // → GoalFileEntry with version
    Read { path: String, version: u64, offset: u64, len: u32 }, // ≤ 1 MiB, bytes follow
    Create { path: String, mode: u32, exclusive: bool, session_id: Option<SessionId> },
    Write { path: String, base_version: Option<u64>, size: u64, sha256: [u8; 32],
            upload_id: Uuid, session_id: Option<SessionId> },   // bytes follow, then commit
    Mkdir { path: String, session_id: Option<SessionId> },
    Remove { path: String, session_id: Option<SessionId> },
    Rename { from: String, to: String, replace: bool, session_id: Option<SessionId> },
}
pub struct GoalFileEntry { pub path: String, pub kind: FileKind, pub size: u64,
                           pub version: u64, pub mode: u32, pub modified: i64 }
pub enum GoalFileError { NotFound, Exists, NotEmpty, QuotaExceeded, TooLarge, Unavailable }
// node.rs
Command::MountGoalFiles { computer_id: ComputerId }   // node then sends GuestRequest::MountGoalFiles { path }
```

`upload_id` should be a typed id in `sf_core::ids`, not a bare `Uuid`.

`sf-core::store::BlobStore` gains four methods. `list` is **not** needed, because listing comes from Postgres.

```rust
async fn get_range(&self, key: &str, range: std::ops::Range<u64>) -> StoreResult<Bytes>;
async fn put_stream(&self, key: &str, body: BoxStream<'static, StoreResult<Bytes>>) -> StoreResult<()>;
async fn presign_get(&self, key: &str, ttl: Duration) -> StoreResult<Option<String>>; // None: stream instead
async fn presign_put(&self, key: &str, ttl: Duration) -> StoreResult<Option<String>>;
```

Node routes use the node credential as a bearer token: `GET …/computers/{id}/goal-files/{stat,list,open}`, `GET …/objects/{object_id}` (Range; 307 or stream), `POST …/uploads` (returns `upload_id` and a PUT URL), `PUT …/uploads/{id}` (Fs only), `POST …/commit`, `POST …/ops`. Web routes: `GET /v1/goals/{id}/files?dir=`, `GET|PUT|DELETE /v1/goals/{id}/files/content?path=`, `POST /v1/goals/{id}/files/rename`.

```sql
CREATE TABLE goal_files (
  goal_id UUID NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
  path TEXT COLLATE "C" NOT NULL, parent TEXT COLLATE "C" NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('file','dir')),
  object_id UUID, size BIGINT NOT NULL DEFAULT 0, sha256 BYTEA, mode INT NOT NULL,
  version BIGINT NOT NULL, modified_at TIMESTAMPTZ NOT NULL,
  modified_by_session UUID, modified_by_user UUID,
  PRIMARY KEY (goal_id, path));
CREATE INDEX goal_files_parent ON goal_files (goal_id, parent);
CREATE TABLE goal_file_objects (
  id UUID PRIMARY KEY, goal_id UUID NOT NULL, size BIGINT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL, committed_at TIMESTAMPTZ, released_at TIMESTAMPTZ);
```

### Crates

| Crate | Use | Maturity and fit |
|---|---|---|
| `fuser` 0.20.0 (Dec 2026, ~2.6M recent downloads) | FUSE in `sf-guest` | Standard Rust FUSE crate; pure Rust without the `libfuse` feature; `unsafe` only inside the dependency; fine for static glibc. |
| `object_store` 0.14.3 (Apache Arrow, ~39M recent downloads) | `S3BlobStore` in `sf-db` | Ranged GET, streaming PUT, `Signer::signed_url`, S3/R2/MinIO. Uses reqwest 0.13 like the workspace. Its `aws` feature pulls `aws-lc-rs`; try `default-features = false, features = ["aws-base", "reqwest", "ring"]` to stay on ring. |
| `reqwest` (already a workspace dependency) | `sf-node` | HTTPS calls to the control plane. |

`aws-sdk-s3` is a large tree with `aws-lc-rs` and nothing here needs it. `opendal` would be a second abstraction over `BlobStore`.

### Prior art

- **Copy** from [JuiceFS](https://juicefs.com/docs/community/architecture/): metadata in a database, immutable data objects, close-to-open. **Avoid** its chunk/slice layout and compaction.
- **Copy** [Mountpoint for S3](https://github.com/awslabs/mountpoint-s3/blob/main/doc/SEMANTICS.md)'s chunked ranged reads and immutable cache. **Avoid** its key-as-path model (no rename outside Express One Zone, no directory rename).
- **Avoid** [E2B's recipe](https://e2b.dev/docs/sandbox/connect-bucket) of S3 keys inside the sandbox; **copy** Cloudflare Sandbox 1.0, whose [bucket mounts](https://developers.cloudflare.com/sandbox/sdk/migrate/bucket-mounts/) keep credentials outside.
- **Avoid** [Modal Volumes](https://modal.com/docs/guide/volumes)' explicit `commit`/`reload`, which agents would forget; **copy** its plain "last write wins" statement. [Daytona volumes](https://www.daytona.io/docs/en/volumes) are the same shape as ours: FUSE over S3, shared, last write wins.

**Runner-up.** Unmodified s3fs or Mountpoint in the guest with placeholder keys, the node re-signing each request with SigV4 for the goal's prefix (Cloudflare's `S3Mount` pattern). Less filesystem code of our own, but bucket credentials on every node, no atomic rename or real directories, and nowhere to enforce quotas or record writes.

### Build order

1. **Guest kernel with FUSE.** Build the 6.1 kernel in Nix from Firecracker's CI config plus `CONFIG_FUSE_FS=y`, used by `scripts/build-guest-image`. Test: `/dev/fuse` exists in a booted guest.
2. **S3 BlobStore and the trait methods.** The four new `BlobStore` methods in `sf-core`, `FsBlobStore` and `MemoryBlobStore` updated, `S3BlobStore` in `sf-db` on `object_store`, and a server option to choose it (`s3://bucket/prefix`). Test against MinIO when `SF_TEST_S3_URL` is set.
3. **Goal file store in the control plane.** Migration, `sf-db` goal files, quotas, GC job, audit, the web routes and the node routes (stream or redirect).
4. **The mount.** The `sf-proto::goal_files` messages, vsock port 55 in `sf-firecracker`, the node relay and chunk cache, `MountGoalFiles`, and the FUSE filesystem in `sf-guest`. Test: two computers on one node, and a write in one visible in the other after close.

## Question 2: the GitHub App

### Recommendation

One App per instance, created by the **manifest flow**; each org links **one installation**, verified with a user access token plus an org-admin check. The control plane signs JWTs with **`ring`**, mints installation tokens, and gives goal computers a contents-write token as two existing `SecretRule`s (**no proto change** for github.com), refreshed 15 minutes before expiry. The server opens pull requests with a token scoped to that repository and tracks them by **GraphQL polling**; webhooks, when they arrive, only trigger an immediate poll.

**Creating the App.** The instance owner enters a name, github.com or a GHES host, an optional owning GitHub organisation, and whether GitHub can reach the instance. The browser auto-submits `manifest` and `state` to `https://github.com/organizations/ORG/settings/apps/new` (or `/settings/apps/new`) ([manifest docs](https://docs.github.com/en/apps/sharing-github-apps/registering-a-github-app-from-a-manifest)):

```json
{ "name": "…", "url": "<origin>", "public": false,
  "redirect_url": "<origin>/v1/github/app/callback",
  "callback_urls": ["<origin>/v1/github/oauth/callback"],
  "request_oauth_on_install": true,
  "hook_attributes": { "url": "<origin>/v1/github/webhook", "active": <reachable> },
  "default_events": ["pull_request", "pull_request_review", "check_suite", "status"],
  "default_permissions": { "contents": "write", "pull_requests": "write", "checks": "read",
                           "statuses": "read", "members": "read" } }
```

- **`<origin>`** is the browser's origin, not `SF_PUBLIC_URL` (the nodes' URL). Redirects are browser redirects, so an instance on `localhost` can create the App; only webhooks need inbound reachability.
- The callback exchanges `code` at `POST /app-manifests/{code}/conversions` (within an hour), stores `id`, `slug`, `client_id`, `client_secret`, `webhook_secret` and `pem` encrypted like secrets, and reads the bot user id from `GET /users/{slug}[bot]`.
- `public: false` lets only the owning account install; a multi-org instance ticks "public" in the form.

**Permissions.** `contents: write` (clone, push), `pull_requests: write` (the server opens PRs), `checks: read` and `statuses: read` (status rollup), `members: read` (only to verify org admins when linking); `metadata: read` is implicit. No `workflows`, so GitHub refuses pushes that change `.github/workflows`; no `administration` or `issues`. `contents: write` also allows pushing to the default branch: orgs should protect it with a ruleset, and decision 25's push approval belongs in the node proxy (`git-receive-pack`) as its own issue.

**Linking an installation safely.**
1. An org Owner or Admin calls `POST /v1/github/install`. The server stores the hash of a single-use `state` (org, user, 10-minute expiry) and redirects to `https://github.com/apps/{slug}/installations/new?state=…`; `state` survives only on that URL.
2. With `request_oauth_on_install`, GitHub returns to the callback URL with `code`, `installation_id`, `setup_action` and `state`. `installation_id` can be spoofed ([setup URL docs](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/about-the-setup-url)).
3. The server consumes `state` for the same signed-in user, exchanges `code` at `POST /login/oauth/access_token`, and requires `installation_id` in `GET /user/installations`. That list includes installations where the user can merely read one repository, so additionally: for an organisation, `GET /orgs/{login}/memberships/{user}` with an installation token must say `role: admin`; for a user account, `account.id` must be the user's id.
4. `installation_id` is the primary key and `org_id` is unique, so an installation linked elsewhere is refused (`github.link_refused`). The user token is discarded.
5. When a GitHub owner approves a member's request later, `state` is lost; "Link existing installation" runs the same OAuth and admin checks without installing.

**Minting tokens.**
- **JWT:** `iat = now − 60 s`, `exp = now + 9 min`, `iss = client_id`, signed with `ring::signature::RsaKeyPair::from_der` (GitHub issues PKCS#1) and `RSA_PKCS1_SHA256`, PEM parsed with `rustls-pki-types`. Adds `ring = "0.17"` to the workspace; it is already in `Cargo.lock` through rustls. The runner-up `jsonwebtoken` 12 forces `aws_lc_rs` (a second C crypto build) or `rust_crypto` (the `rsa` crate, [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071.html)).
- **Computer token:** `POST /app/installations/{id}/access_tokens` with `permissions: {contents: write, metadata: read, pull_requests: read, checks: read, statuses: read}` over the installation's repositories, since the orchestrator picks repositories as it goes. One cached token per (installation, permission set) serves all the org's goal computers. The **pull-request token** uses `repositories: [repo]`, `permissions: {pull_requests: write}`. Tokens last one hour ([installation auth](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/authenticating-as-a-github-app-installation)).
- **Refresh:** the scheduler mints a new token when the cached one has under 15 minutes left and `SecretDeliverer` re-sends `SetComputerSecrets`; after a control plane restart, `deliver_node` on reconnect mints afresh.
- **Push in flight:** a push is a GET to `info/refs` then a POST to `git-receive-pack`; each carries the token current when it starts, and the old token stays valid at least 15 more minutes, so neither fails.

**Git versus REST.** Git takes the token as the Basic password with the user name `x-access-token`; REST and GraphQL take `Authorization: Bearer` (same docs). On github.com these are two hosts, so the existing types already express both:

```rust
SecretRule { name: "github-git".into(), hosts: vec!["github.com".into()],
             inject: SecretInjection::BasicAuth { username: "x-access-token".into() }, value: token.clone() }
SecretRule { name: "github-api".into(), hosts: vec!["api.github.com".into()],
             inject: SecretInjection::Header { header: "authorization".into(), prefix: "Bearer ".into() }, value: token }
```

Pitfall: upper-case user secret names sort before `github-*`, so a user secret bound to `github.com` would win. `deliver_computer` must drop personal, org and minion rules overlapping the App's hosts on goal computers (server-only). `sf-guest` should set `GIT_TERMINAL_PROMPT=0` for its children, so a repository outside the installation fails fast instead of prompting.

**GHES.** Web `https://HOST`, REST `https://HOST/api/v3`, GraphQL `https://HOST/api/graphql`, same manifest flow. Git and API share **one host**, so this needs the only proto change: `SecretRule.path_prefix: Option<String>` (serde default), matched by the node; `github-api` (`/api/`) sorts before `github-git`. Data-residency `SUBDOMAIN.ghe.com` has two hosts like github.com.

**Commit identity.** `{slug}[bot]` and `{bot_user_id}+{slug}[bot]@users.noreply.github.com`, where the number is the bot user's id, not the App id ([example](https://josh-ops.com/posts/github-apps-commit-email/)). Not a credential: when a goal computer is `Running`, the server writes `/etc/gitconfig` (name, email, empty `credential.helper`) through the existing file session.

**Pull requests.** The `open_pull_request` tool (repository, head, base, title, body, draft, task) makes the server check that the installation covers the repository and the head branch exists, apply the frozen policy's boundary rule (decision 25, an approval if required), call `POST /repos/{o}/{r}/pulls`, insert the row and record `pull_request.opened` (agent actor, `on_behalf_of`). A second request for the same (goal, repository, head), or GitHub's 422 "already exists", returns the existing record. Status comes from one GraphQL `nodes(ids:)` query per installation over open PRs (`state`, `merged`, `isDraft`, `reviewDecision`, `headRefOid`, `statusCheckRollup`): every 60 s without webhooks, plus `GET /app/installations` every 10 min for suspensions. With webhooks: verify `X-Hub-Signature-256` (`hmac`, `sha2`), dedupe on `X-GitHub-Delivery`, treat a delivery as "poll this PR now", and keep a 15-minute backstop. Merged, closed, failing checks, changes requested or approved post a message to the orchestrator.

**Rate limits.** An installation gets 5,000 to 12,500 REST requests per hour (15,000 on Enterprise Cloud), and content creation is capped at 80 per minute ([rate limits](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api)). Agents' own `gh` calls share this pool, so the server polls through GraphQL and pauses below 10% `x-ratelimit-remaining`.

**Audit.** `github.app_created`, `github.installation_linked`/`unlinked`/`suspended`, `github.link_refused` (denied, with reason), `github.token_issued` (installation, permissions, expiry; never the token), `pull_request.opened`, `pull_request.open_refused`. Delivery and use are already `secret.delivered`/`secret.used`; a bad webhook signature is only a `warn!`.

### Schema, routes, proto

```sql
CREATE TABLE github_app (
  id SMALLINT PRIMARY KEY CHECK (id = 1), app_id BIGINT NOT NULL, slug TEXT NOT NULL,
  client_id TEXT NOT NULL, bot_user_id BIGINT NOT NULL, web_url TEXT NOT NULL, api_url TEXT NOT NULL,
  private_key_enc BYTEA NOT NULL, client_secret_enc BYTEA NOT NULL, webhook_secret_enc BYTEA NOT NULL,
  webhooks_enabled BOOLEAN NOT NULL, created_by UUID NOT NULL, created_at TIMESTAMPTZ NOT NULL);
CREATE TABLE github_installations (
  installation_id BIGINT PRIMARY KEY, org_id UUID NOT NULL UNIQUE REFERENCES orgs(id),
  account_id BIGINT NOT NULL, account_login TEXT NOT NULL,
  account_kind TEXT NOT NULL CHECK (account_kind IN ('organization','user')),
  suspended_at TIMESTAMPTZ, linked_by UUID NOT NULL, linked_at TIMESTAMPTZ NOT NULL);
CREATE TABLE github_link_states (
  state_hash BYTEA PRIMARY KEY, purpose TEXT NOT NULL CHECK (purpose IN ('create_app','install','link')),
  org_id UUID, user_id UUID NOT NULL, expires_at TIMESTAMPTZ NOT NULL, used_at TIMESTAMPTZ);
CREATE TABLE goal_pull_requests (
  id UUID PRIMARY KEY, goal_id UUID NOT NULL REFERENCES goals(id), task_id UUID, session_id UUID,
  installation_id BIGINT NOT NULL, repo_id BIGINT NOT NULL, repo_full_name TEXT NOT NULL,
  number INT NOT NULL, node_id TEXT NOT NULL, head_ref TEXT NOT NULL, base_ref TEXT NOT NULL,
  head_sha TEXT NOT NULL, url TEXT NOT NULL, title TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('open','closed','merged')), draft BOOLEAN NOT NULL,
  review TEXT NOT NULL CHECK (review IN ('none','review_required','approved','changes_requested')),
  checks TEXT NOT NULL CHECK (checks IN ('none','pending','success','failure')),
  opened_by_principal UUID NOT NULL, created_at TIMESTAMPTZ NOT NULL, synced_at TIMESTAMPTZ NOT NULL,
  UNIQUE (repo_id, number));
CREATE TABLE github_webhook_deliveries (delivery_id UUID PRIMARY KEY, received_at TIMESTAMPTZ NOT NULL);
```

**Routes.** The org comes from the auth context.
- `GET /v1/github` returns the App's status and this org's installation.
- `POST /v1/github/app/manifest` (instance owner) and `GET /v1/github/app/callback`.
- `POST /v1/github/install` and `POST /v1/github/link` (org Owner/Admin), and `GET /v1/github/oauth/callback`.
- `DELETE /v1/github/installation` and `GET /v1/github/repositories`.
- `POST /v1/github/webhook`, unauthenticated and checked by HMAC.
- `GET|POST /v1/goals/{id}/pull-requests` and `POST /v1/goals/{id}/pull-requests/{pr}/refresh`.

**Contract changes.**
- `sf-proto`: none for github.com, and `SecretRule.path_prefix` for GHES only.
- `sf-core`: a new `Permission::GithubManage` (a public `sf-core` type, so the issue must name it) and a typed `PullRequestId`.

**Runner-up.** A token per goal scoped with `repositories` to the goal's recorded repositories. Stronger, but the board does not record repositories yet; adopt it once tasks carry one.

### Build order

1. **App creation and linking.** Migration, manifest flow, encrypted storage, link and verify, unlink, `GithubManage`, audit, and the settings page.
2. **Tokens to computers.** The `ring` JWT signer, token minting and cache, the two rules in `SecretDeliverer` with overlapping rules dropped, refresh before expiry, `/etc/gitconfig` and `GIT_TERMINAL_PROMPT=0`.
3. **Pull requests.** The tool and API route, the scoped pull-request token, `goal_pull_requests`, GraphQL polling, the webhook endpoint, orchestrator wake-ups, and rate-limit backoff.
4. **GHES** (only when someone asks for it). `SecretRule.path_prefix` in `sf-proto` and `sf-node`, plus a GHES host in the create form.
