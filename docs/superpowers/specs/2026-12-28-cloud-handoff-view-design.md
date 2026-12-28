# Hand-offs, a server with no home PC, and a browsing page

For one person with several agents. No teams, no hosted service.

## Hand-offs

- One folder per hand-off, `handoffs/<id>/`: `task.md`, `claim-N.md`,
  `release-N.md`, `done.md`. State is read from which files exist.
- Each file is created only if absent, so the file system decides a race
  between two claimers, also between two server processes. Nothing is edited,
  which keeps the add-only rule.
- A claim belongs to a session, not only to an agent, and lapses after 24
  hours, because sessions die without saying so.
- Waiting work is shown with the index: every agent loads it already, so no
  new polling. The dream reads hand-offs as evidence and never changes them.

## A server with no home PC

- `serve --public`: one address, any issued token. The alternative was a door
  per agent, but that needs a domain name per agent on a cloud host. The cost
  is that one leaked token works at the shared address, so every caller gets
  only what a door gives.
- The nightly dream runs in the same container with Claude Code signed in to
  the owner's plan. The roadmap's earlier idea, a connected agent doing the
  dream over MCP, needs write access to pages over the network; it is not
  needed for this and is left out.
- Moving copies the folder, `.lucid` included, so tokens keep working.

## Browsing page

- Rendered by the server, no script, nothing loaded from elsewhere: agents
  write the notes, so their text is untrusted.
- Signed in by a one-time code from the machine that holds the memory. Typing
  an agent's token into a browser would leave it there, and it can write.
- Not on doors: a door belongs to one agent, not to the owner.
