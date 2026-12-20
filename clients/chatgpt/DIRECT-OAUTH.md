# Direct ChatGPT MCP (optional, development)

The Sites relay described in [README.md](README.md) is unchanged. It continues
to use its own bearer door at `/mcp`. Direct MCP uses a separate opt-in endpoint
on a separately configured loopback-only ChatGPT door:

- MCP: `https://<public-host>/oauth/mcp` (stateless Streamable HTTP POST)
- Protected resource discovery:
  `https://<public-host>/.well-known/oauth-protected-resource/oauth/mcp`
- OAuth scope: `lucid-dream.chatgpt`

The endpoint requires OAuth on every MCP request, including discovery and
Events. GET/DELETE return 405 after authorization; they do not expose the
legacy SSE stream. MCP Events subscriptions use their existing signed webhook
transport, not SSE. Existing `/mcp`, path-token, pairing and health routes are
unchanged; OAuth tokens are not accepted on the bearer routes.

## Authorization server contract

This is an OAuth **resource server**, not an authorization server. Use an
established HTTPS authorization server; do not build a password login or
exchange existing Lucid Dream bearer tokens for OAuth tokens.

The provider must support the ChatGPT authorization-code flow with S256 PKCE,
OAuth authorization-server metadata, the exact ChatGPT callback URI and CIMD
(preferred) or dynamic client registration, and the RFC 8707 resource parameter.
See [OpenAI authentication](https://developers.openai.com/plugins/build/auth)
and [MCP authorization](https://modelcontextprotocol.io/specification/latest/basic/authorization).

Configure the provider to admit only the owner's account and the intended
ChatGPT client, grant the single scope and audience above, and expose an
authenticated RFC 7662 introspection endpoint. Its response for an access
token must include:

- `active: true`, exact `iss`, exact owner `sub`, and exact `client_id`
- exact canonical resource as `aud` (string or a one-element array)
- `token_type: "Bearer"`, integer unexpired `exp`, and a valid `nbf` if present
- `scope` containing `lucid-dream.chatgpt` as a space-delimited scope

A provider that omits any mandatory claim or cannot distinguish access tokens
from other tokens is not compatible without an appropriate provider-side
configuration. Token validation does not follow redirects or cache results;
unavailability fails closed. Credentials and token values are never logged.

## Future deployment prerequisites (not performed)

Reserve a separate ChatGPT door label, e.g. `chatgpt/oauth`, without rotating
or replacing the Sites relay's label. The operator will need to create and
manage this label separately. Configure these process environment variables
using a secure deployment mechanism; do not put credential values in source,
shell history or a public configuration:

| Variable | Required value |
| --- | --- |
| `LUCID_OAUTH_RESOURCE` | exact public HTTPS MCP URL ending in `/oauth/mcp` |
| `LUCID_OAUTH_ISSUER` | exact HTTPS issuer from provider discovery |
| `LUCID_OAUTH_INTROSPECTION_URL` | trusted HTTPS RFC 7662 endpoint |
| `LUCID_OAUTH_SUBJECT` | owner's immutable provider subject |
| `LUCID_OAUTH_CLIENT_ID` | exact registered ChatGPT OAuth client ID (CIMD URL or DCR ID) |
| `LUCID_OAUTH_INTROSPECTION_CLIENT_ID` | resource server's introspection client ID |
| `LUCID_OAUTH_INTROSPECTION_CLIENT_SECRET` | resource server's introspection credential |

After separate approval to deploy, run the new binary with a dedicated loopback
listener using `serve --root <memory-dir> --bind 127.0.0.1:<port> --only
chatgpt/oauth --chatgpt-oauth`. The label must already exist. No OAuth routes
are enabled on the main listener or other doors by default. Publish only the
dedicated endpoint and discovery paths via an approved HTTPS reverse proxy;
do not expose the main listener or alter the existing Sites relay/tunnel.
Configure the provider's exact resource URL and ChatGPT callback from the
connection management page; confirm the account is eligible for a custom MCP
connection. Perform an end-to-end authorization and webhook delivery test
before production use.

All OAuth requests run as the existing `chatgpt` agent through the same sealed
door policy, including the existing explicit agent trust setting and public-
only webhook policy. The OAuth entry is bound to the existing door token hash
at startup: removing or replacing that label disables it until restart.
Revoke grants at the provider as well for durable revocation across restarts.
Existing event subscriptions retain their original lifecycle, so unsubscribe
or expire them separately when disconnecting. They deliver pointers only,
not message text. Never make the ChatGPT agent trusted merely to enable OAuth.
