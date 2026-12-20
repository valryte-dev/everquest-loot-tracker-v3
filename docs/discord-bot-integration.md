# Discord bot integration

## Purpose

The Discord bot in `C:\Projects\Timers` aggregates live spawn information from any number of desktop trackers without reading or writing their databases. Every tracker remains authoritative for its own kill evidence, corrections, windows, global timers, and catalog rules. Discord is the outbound transport and the bot maintains the shared read model.

## Multi-client flow

Geb's daily countdown is local to the desktop tracker. It is not posted to Discord; other timer types continue to sync.

```text
EverQuest logs -> local tracker -> SQLite outbox -> Discord webhook channel
                                                       |
                                                       v
                                              Discord bot shared store
                                                       |
                                                       v
                                         !timers / !timer / !globals
```

On the Spawn Timers page, save the dedicated channel's Discord webhook and select **Pair Discord** under **Discord timer sync**. The tracker uses OAuth Authorization Code with PKCE and requests only the `identify` scope. It uses the access token once to read the account ID, handle, and avatar, then discards the token; no Discord password, access token, or refresh token is retained. The verified handle and avatar become the visible author identity for that installation's reports. A manual handle remains available as a fallback.

The webhook URL is stored in the operating-system credential manager, never SQLite. The verified Discord ID, handle, and avatar URL are stored in local application settings. The tracker publishes compact, table-like Discord Markdown cards containing the mob, zone, evidence, cycle, and Discord-localized spawn times. A subdued `ELT_TIMER_V1` event ID in the footer lets the bot deduplicate reports without exposing raw JSON. Raw log lines are never transmitted. Discord still shows its required `APP` badge because the transport is a webhook; Discord does not allow a webhook to impersonate the user's account.

### Discord application OAuth setup

The bot's Discord application ID is `1385000214699704481`. In the Discord Developer Portal:

1. Open the application's OAuth2 settings and enable **Public Client**.
2. Register this exact redirect URI: `http://127.0.0.1:19119/callback`.

The loopback listener exists only during the two-minute pairing window and validates a random OAuth state plus the PKCE verifier. No client secret is embedded in the desktop app.

The outbox retries every ten seconds and survives restarts. Event IDs are deterministic, so multiple players observing the same kill do not create duplicate shared timers. The bot also coalesces reports for the same mob and zone and persists its shared read model under `%LOCALAPPDATA%\EverQuestTimersDiscordBot\shared-timers.json`.

## Legacy localhost boundary

The existing read-only localhost service remains available for diagnostics and backward compatibility:

```text
GET /api/v1/spawn-timers
```

The legacy bot-to-local-app activity endpoint remains available during migration:

```text
POST /api/v1/bot-activities
```

Only `!tod` and `!update` commands for mobs recognized by the tracker catalogue are accepted. Discord message IDs provide idempotency, so bot retries and application restarts cannot duplicate a timer. Imported activity is stored separately from combat/log evidence in `discord_timer_activities`.

The response uses the canonical `SpawnTimerSnapshot` contract produced by `application/spawn_timers.rs`. The endpoint is served only on `127.0.0.1`; it is not a public network listener and must not be opened directly to the internet.

The tracker selects the first available port from `8765` through `8795`. The bot probes that same range when no explicit base URL is configured. An explicit `LootTracker:BaseUrl` can be provided to the bot for a private authenticated proxy or VPN endpoint.

## Bot commands

- `!tracker` reports whether the bot can reach the desktop tracker.
- `!timers`, `!spawns`, and `!list` show active zone/window timers.
- `!timer <mob name>` displays one matching active timer and its evidence.
- `!globals` shows server-wide recurring timers.
- `!quake` shows the last confirmed quake start for each known server; `!quake Green` filters to one server. The desktop shares the latest confirmed start per server through the existing outbox. Warning messages remain local, and older reports cannot replace a newer start.
- `!windows`, `!inwindow`, or `!window` show every tracked mob currently inside its spawn window.
- `!upcoming [hours]` shows windows opening in the requested range; it defaults to 24 hours and accepts 1 through 168.
- `!window <hours>` is the compact equivalent of `!upcoming <hours>`.

The bot checks shared timers every 15 seconds and posts an orange **IN WINDOW** alert when a variable-window mob reaches its opening time. Announcement receipts and the selected timer channel are stored in the bot's shared timer document, so restarts do not repeat an already announced window. The most recent valid tracker webhook channel becomes the announcement channel; the configured guild timer channel is used on the first upgraded start.

The bot's older JSON timer table remains intact for legacy commands. Shared read commands now use the bot's persistent shared store and do not require a Loot Tracker process on the bot machine.

The bot keeps an append-safe outbox under `%LOCALAPPDATA%\EverQuestTimersDiscordBot`. Failed deliveries retry every 15 seconds, allowing the tracker to catch activity posted while the desktop app was closed.

## Future shared data

Add future read models as separate `/api/v1/...` resources owned by their feature modules. Do not expose the database file or reuse the full application snapshot. Each endpoint must be bounded, typed, read-only unless explicitly designed otherwise, and independently versioned when its compatibility contract changes.
