# lucid-dream on a server, with no home computer

One container holds the memory, serves every agent at one HTTPS address, and
runs the nightly dream. Nothing at home has to stay on, and there is no
tunnel.

Know this first:

- **Your memory then lives on a rented machine.** Whoever runs that machine
  could read it. At home, only you can.
- **It is on the public internet.** Every request needs a token, and full
  session records stay sealed as they are at a door.
- **The dream needs Claude Code signed in on the server.** Anthropic asks for
  [4 GB of memory](https://code.claude.com/docs/en/setup) for it. The memory
  server alone needs far less, and works without the dream.

## Set it up

You need a Linux server (x64 or ARM) with
[Docker](https://docs.docker.com/engine/install/), ports 80 and 443 open, and
a domain name that points at it. On the server:

```bash
git clone https://github.com/jksim26/lucid-dream && cd lucid-dream/cloud
```

```bash
cp .env.example .env
```

Fill in `.env`. For the dream's sign-in, run `claude setup-token` on your own
computer; it prints a one-year token for your Claude plan. Then start it:

```bash
docker compose up -d --build
```

Give each agent a token. Until the first one exists, nobody is let in:

```bash
docker compose exec lucid-dream lucid-dream token add claude
```

Connect the agents as in the [main guide](../README.md#connect-the-agents),
with these addresses:

| Agent | Address |
| --- | --- |
| Claude Code, Codex, anything that can send a header | `https://<domain>/mcp` and its token |
| Claude app, or any app that takes only an address | `https://<domain>/mcp/<token>`; keep it as secret as the token |
| ChatGPT, Muse | `https://<domain>/oauth/mcp`; make the sign-in code with `docker compose exec lucid-dream lucid-dream pair chatgpt --oauth` |
| Gemini | `https://<domain>/oauth/mcp`; first save its redirect URI ([steps](../README.md#gemini-app)), then `docker compose exec lucid-dream lucid-dream pair gemini --oauth` |
| You, in a browser | `https://<domain>/view`; make the code with `docker compose exec lucid-dream lucid-dream view` |

Everyone is treated as through a door, so no agent can read full session
records or add a rule directly until you name it trusted:

```bash
docker compose exec lucid-dream lucid-dream trust add claude
```

## Move an existing memory here

Copy the whole folder, `.lucid` included: it holds the tokens' hashes, so every
agent keeps its token and only its address changes. A `--backup-to` file is
not enough, because it leaves `.lucid` out.

1. Stop the server at home, so nothing is written during the move.
2. There, pack the folder:

   ```bash
   tar -C <memory dir> --exclude=.lucid/index -cf memory.tar .
   ```

3. Copy `memory.tar` to `lucid-dream/cloud` on the server, for example with
   `scp`. Then replace the new, empty memory with it. **This deletes what the
   server's memory holds now:**

   ```bash
   docker compose stop lucid-dream
   ```

   ```bash
   docker compose run --rm -T --no-deps lucid-dream sh -c 'find /memory -mindepth 1 -delete && tar -C /memory --no-same-owner -xf -' < memory.tar
   ```

   ```bash
   docker compose start lucid-dream
   ```

4. Give each device the new address. Keep the folder at home until the first
   dream here has gone well, but do not start its server again: the two would
   drift apart.

What pointed at the home computer itself stops working: a webhook to an
address there, and [tools from another server](../README.md#tools-from-another-server).

## Look after it

Back it up to another machine; run this on that machine. The file holds the
memory and its history, unencrypted, and no tokens:

```bash
ssh <server> 'cd lucid-dream/cloud && docker compose exec -T lucid-dream git -C /memory bundle create -q - --all' > memory.bundle
```

It holds what has been committed, which each dream does. `git clone
memory.bundle` brings it back.

Update to the newest release and the newest Claude Code:

```bash
git pull && docker compose build --pull --no-cache && docker compose up -d
```

See how it is doing:

```bash
docker compose logs --tail 50 lucid-dream
```

`docker compose down` keeps the memory. `docker compose down -v` **deletes
it**.

## Without Docker Compose

A host that runs a container for you and adds HTTPS itself needs only the
`Dockerfile`: give it lasting storage at `/memory` and `/config`, and set
`LUCID_DOMAIN`, `DREAM_AT` and `TZ`. It listens on `PORT`, or 7878. Run one
copy only.

Without a container, run `lucid-dream serve --public --bind 127.0.0.1:7878`
behind any proxy that adds HTTPS. Never expose that port itself: it speaks
plain HTTP.
