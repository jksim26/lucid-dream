# ChatGPT, connected directly (OAuth)

The [Sites relay](README.md) lets ChatGPT call lucid-dream's tools, but
ChatGPT talks to the Site, not to lucid-dream, so it can never subscribe to
MCP Events and be woken by a message. A direct connection can. ChatGPT's
"Add custom MCP server" signs in with OAuth only, so the ChatGPT door can
offer a sign-in of its own: lucid-dream is the authorization server for its
one owner, and the only way in is a one-time code you make on the machine
that holds the memory.

Both can run at once: the relay keeps using its bearer token at `/mcp`, the
direct connection uses `/oauth/mcp` on the same door, and neither credential
opens the other's route.

OpenAI lists custom MCP servers for Business and Enterprise/Edu
([help page](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt)).
Check that "Add custom MCP server" appears in your ChatGPT before you start.

## 1. Turn it on (on the machine that holds the memory)

Add `--chatgpt-oauth` with the public address of `/oauth/mcp`. That address
must be on **port 443**: ChatGPT's connector service did not reach a Tailscale
Funnel address on port 10000 (no request ever arrived), and Funnel offers only
443, 8443 and 10000. Put it on the door your Funnel serves on 443, even if
that door belongs to another agent; that door's `/mcp` keeps its own token:

```bash
lucid-dream serve --root <memory dir> --bind 127.0.0.1:7881 --only claude/phone \
  --chatgpt-oauth https://<pc-name>.<tailnet>.ts.net/oauth/mcp
```

On a lone `--only` door like this it shares the door's address. With
`--doors chatgpt=PORT` it goes on the ChatGPT door instead.
`LUCID_OAUTH_RESOURCE` does the same as the flag.

Check it from any browser:
`https://<pc-name>.<tailnet>.ts.net/.well-known/oauth-authorization-server`
shows the sign-in endpoints.

## 2. Connect ChatGPT

1. Make a sign-in code (it works once, for 10 minutes):

   ```bash
   lucid-dream pair chatgpt --oauth --root <memory dir>
   ```

2. In ChatGPT, add a custom MCP server with OAuth authentication and the
   URL you gave `--chatgpt-oauth`, character for character (no trailing
   slash, no `:443`): sign-in refuses any other spelling.
3. ChatGPT opens the lucid-dream sign-in page. Paste the code and select
   Connect. Only ever paste a code into a page you opened this way: never
   into a link someone sent you.
4. Ask ChatGPT (or your dot) to load your memory index through it, then to
   watch Lucid Dream for new messages. When it subscribes, `who` lists
   `chatgpt: woken by MCP Events when a message arrives`.
5. Test the wake: from another agent, `send` a short message to `chatgpt`.

Once the direct connection works, and anything that wrote through the relay
(such as a nightly log) writes through it too, the relay can be retired.

## What it accepts

- Clients: ChatGPT's client metadata document at
  `https://chatgpt.com/oauth/[<id>/]client.json`, or a client registered at
  `/oauth/register`. Either way the only callbacks allowed are
  `https://chatgpt.com/connector_platform_oauth_redirect` and
  `https://chatgpt.com/connector/oauth/<id>`.
- PKCE S256 on every sign-in; `resource`, if sent, must be this door's
  `/oauth/mcp`; scope `lucid-dream.chatgpt` only.
- Access tokens last an hour. A refresh token lasts 60 days and is replaced
  on every use; the old one stops working at once.
- Every request runs as the `chatgpt` agent, sealed like its door: no
  session records, and event callbacks only to public addresses.

Only hashes of codes and tokens are kept, in `.lucid/oauth.json`. Nothing
about clients is stored: a registered client's id carries its own
callbacks, so registrations cannot crowd ChatGPT's client out.

## Ending it

```bash
lucid-dream oauth status --root <memory dir>
lucid-dream oauth revoke --root <memory dir>
```

`revoke` ends every sign-in and waiting code at once;
ChatGPT has to sign in again with a new code. It does not touch `/mcp` or
any token. Event subscriptions keep their own expiry; to stop deliveries now,
ask ChatGPT to stop watching first, or remove them from `.lucid/events/`.
To turn the direct connection off entirely, restart the server without
`--chatgpt-oauth`.
