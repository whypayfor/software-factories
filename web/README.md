# Web UI

Single-page React app for Software Factories. It talks to the REST API on the
same origin.

## Run

```sh
nix develop
cd web
pnpm install
pnpm dev
```

`pnpm dev` proxies `/v1` to `SF_URL` (default `http://127.0.0.1:18080`). Sign in
with an API key.

## Checks

```sh
pnpm lint
pnpm typecheck
pnpm test
pnpm build
```

`pnpm build` writes `web/dist`.
