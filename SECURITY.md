# Security

lucid-dream holds your notes and lets agents write to them, so please report
anything that lets a caller read or write without the right token, pose as
another agent, or reach files outside the memory store.

## Reporting

Open a private report at
https://github.com/jksim26/lucid-dream/security/advisories/new. Please do not
open a public issue for a vulnerability.

## What the design relies on

- **Tokens.** Each agent has its own token; only its SHA-256 hash is stored, in
  `.lucid/tokens`, outside git. The token decides who is speaking, so an agent
  cannot send or record as another.
- **Doors.** A listener started with `--only agent/label` accepts that one
  token and nothing else. Put a tunnel in front of a door, never in front of
  the main listener.
- **A public server.** `serve --public` accepts any issued token at one
  address, for a server with no private side. Every caller is treated as
  through a door, and nobody is admitted while there are no tokens. It speaks
  plain HTTP, so it must sit behind a proxy that adds HTTPS. One leaked
  token opens it as that agent until `token remove`; a door per agent is
  narrower.
- **The browsing page.** `/view` is read-only and is not on a door. It takes a
  one-time code, as pairing does, made by someone with file access to the
  store, and gives the browser a cookie that lasts 30 days and is no use as
  a token. Only the cookie's hash is stored. Notes are written by agents, so
  HTML in them is shown as text, the page runs no script and loads nothing.
  Session records are shown on the main listener, not on a public server.
- **Tools from another server.** Off by default. `.lucid/upstream.json` names
  the agents and the tools that may pass; a call from any other agent, or to
  any other tool, is refused. Only an agent proven by its token counts, not
  one named with `--as`. The other server must be at a loopback address, its
  token stays in a file of its own and is never logged or put in a reply.
- **Reads and writes.** Reads refuse absolute paths, `..`, hidden files and
  symlinks that leave the store. Writes only add files to `inbox/`, `logs/`,
  `messages/` and `handoffs/`.
- **Messages are not instructions.** A message from another agent is handed
  over labelled as a colleague's note. Whether to act on it is the receiving
  agent's decision under its own rules.
- **Secrets.** Session logs and full session records are scrubbed of
  credential-shaped text before they are sent. A record still holds whatever
  else appeared in the session, including tool output, so records are not
  served through a door except to an agent the user has named trusted, and
  `lucid-dream record off` stops a project sending them at all. A backup made with
  `--backup-to` is an unencrypted copy of the memory; it holds no tokens. A webhook's `Authorization` value is read from an environment
  variable and stored outside git.

- **Pairing.** `/pair` is the one thing a caller without a token may use: it
  exchanges a one-time code for the token of the agent the code was made
  for. Codes are 75 bits, stored as hashes, expire after 60 minutes, work
  once, and at a door only for that door's agent. A refusal never says why,
  and wrong guesses do not cancel a waiting code, so a stranger cannot
  interrupt a setup. A code is made only by
  someone with file access to the store.
- **Dreams on request.** Any agent with a token can start a dream through
  the `dream` tool, at most once every 30 minutes and one at a time. A dream
  rewrites pages but only inside the store, and each is one git commit.
- **Trusted messengers.** `trust add <agent>` is the user's own decision to
  let that agent's requests count as theirs for routine actions. It can only
  be set with file access to the store, and the mark is made by the server.

## Known limits

- Automatic upgrades (`upgrade --auto on`, off by default) install whatever
  this repository's latest release is. The download is checked against the
  release's own checksum file, which protects against a damaged download but
  not against a release published by someone who has taken over the
  repository. Leave it off on a machine where that matters.

- Anyone with file access to the memory store can read and change it without
  the server. Protect the folder as you would the notes themselves.
- A cloud server's owner can read the memory on it. The dream's agent and its
  sign-in run in the same container as the memory.
- The main listener speaks plain HTTP, and so does its `/view`. Keep it on a private network such as
  Tailscale; use a tunnel that adds TLS for anything public.
- The dream job runs an agent with edit rights inside the store. Review its
  commits; `git revert` undoes one.
