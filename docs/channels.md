# Channels and sync with Atlas

A channel is one frequency your gateway listens on with one modem: for example VARA HF 2300 on
14.105 MHz. The beacon uses the channel list to:

- name the modem in heartbeats: when `report_frequency` is on, the modem of the channel within
  3 kHz of the dial (the same tolerance Atlas uses); otherwise the modem only when every channel
  uses the same one, so the modem never gives away which channel is in use;
- know where to look for running modems (`[detect]`);
- show you which channel the dial is on (`status`, the terminal view, the window).

A channel's identity is its **frequency, modem and variant**, exactly as on Atlas. Its service
code and local `host` are details of it.

## Managing channels without editing the file

```
openrms-beacon channels list
openrms-beacon channels add --modem vara-hf --variant 2300 --frequency 14.105
openrms-beacon channels add --modem vara-fm --variant narrow --frequency 145.050 --host 127.0.0.1:8300
openrms-beacon channels edit 2 --service-code EMCOMM
openrms-beacon channels edit 2 --host -          # "-" clears a field
openrms-beacon channels remove 3
```

- `--frequency` takes MHz (`14.105`, `14.105MHz`), kHz (`14105kHz`) or Hz (`14105000`). A bare
  number with a decimal point, or under 1000, is MHz; a bare whole number from 100000 up is Hz.
- `--modem` and `--variant` are checked against Atlas's lists ([reference](configuration.md#nodechannel-the-gateways-channels));
  `--service-code` defaults to `PUBLIC`; the codes `MERCURY`, `XARA`, `DATA2G`, `AETHER`,
  `MODEM73`, `IONHF` and `VARDEFM` name those modems and can't be used for others.
- Without `--variant`, `add` uses Atlas's default for the modem (2300 for VARA HF, NARROW for
  VARA FM; see the [reference](configuration.md#nodechannel-the-gateways-channels)) and says so.
- `list` numbers the config's channels; `edit` and `remove` take that number.
- With the beacon running, the change goes through it: checked, saved atomically (the old file is
  kept as `beacon.toml.bak`) and reloaded at once. Without it, the file is changed directly. If
  the file changed since you looked, the change is refused: look again.
- The file's comments are not kept by these commands.

The terminal view (`openrms-beacon tui`, screen 2) and the window (`openrms-beacon gui`,
Channels) do the same: `a`/**Add channel**, `Enter`/**Edit**, `d`/**Delete** (asks first). A
row the beacon refuses stays in the form with the reason shown under it.

The file stays the record: channels are ordinary `[[node.channel]]` tables, so you can still
edit them by hand, copy them between machines, or keep them in version control.

## Sync with Atlas

If you already entered your channels on the Atlas website, you don't need to type them again.

```
openrms-beacon channels pull          # shows what would change in the config
openrms-beacon channels pull --yes    # writes it
openrms-beacon channels push          # shows what would change on Atlas
openrms-beacon channels push --yes    # sends it
```

Both show the change first and do nothing without `--yes` (in the terminal view: `p` and `u`,
then `y`; in the window: **Pull from Atlas...** / **Push to Atlas...**, then **Apply**). Lines
read:

| | |
|---|---|
| `+` | added (to the config on pull, to Atlas on push) |
| `~` | the service code changes, or (pull) a config row without a variant takes Atlas's |
| `?` | a config row without a variant that could be several Atlas channels: set its variant |
| `=` | already the same on both sides |
| `local` | in the config, not on Atlas: kept (pull) |
| `atlas` | on Atlas, not in the config: kept on Atlas (push) |
| `skip` | a config row without a frequency: never pushed |

### Automatic sync

`[beacon] sync_channels` makes the beacon do it on its own, at start, after every reload, and
every `sync_every_h` hours (default 6):

- `"off"` (default): the config's channels are the list; Atlas is asked only when you pull or push.
- `"pull"`: **Atlas is the source of truth.** The beacon uses Atlas's channels for frequency
  matching, detection and display, without rewriting your file; config rows Atlas doesn't have
  are added to the list and marked **local only**. Your `host` settings apply to the Atlas
  channels they match. If Atlas can't be reached, the last list fetched stays in use (or the
  config's, before the first fetch); it is never replaced by an empty one.
- `"push"`: the config is the source of truth. The beacon sends what Atlas lacks, and only when
  something differs.

A sync that Atlas refuses (no `gateways:write` scope, not your gateway, a Winlink listing) stops
until the next reload and says why in the log and on the Channels screen. Network errors retry
after 10 minutes.

### The conflict rule

The two sides are matched by frequency, modem and variant. A config row without a variant (as
older configs have) matches the Atlas channel on the same frequency and modem when Atlas has
exactly one; pull then writes Atlas's variant into the row, so a second pull changes nothing. If
Atlas has several there, the row is shown as ambiguous (`?`), push is refused until you set its
variant, and nothing is guessed. **Pull**: for a channel both sides
have, Atlas wins (its service code replaces the config's; your local `host` is kept); channels
only on Atlas are added to the config; channels only in the config are kept and shown as `local`.
Pull never removes a config row, and always shows what it changes. **Push**: for a channel both
sides have, the config's service code wins if the config sets one (a row without `service_code`
leaves Atlas's alone); channels only in the config are added to Atlas; channels only on Atlas are
sent back unchanged, with all their details (notes, antenna, hours and so on). Push never
deletes or blanks anything on Atlas: to delete a channel there, use the website. Neither side
ever deletes automatically; deleting is something you do, on the side you mean. If Atlas's list
changes between a preview and its apply in the terminal view or the window, the apply is
refused: preview again.

### Claimed Winlink listings

A Winlink listing you claimed on Atlas takes heartbeats, but its channels come from Winlink's own
list. You can pull them (and `sync_channels = "pull"` uses them for frequency matching and shows
them), but push is refused, by the beacon before anything is sent and by Atlas (409) if it
gets that far. Change those channels in Winlink.

### Rate limits

Each API key gets, per hour: 600 reads (`gateways:read`), 600 writes (`gateways:write`), 120
heartbeats. A pull or a preview is one read. A push is one read and, only when something
changed, one write; writes share the `gateways:write` budget with declaring the gateway down
(which also has its own 30 an hour). Automatic sync every 6 hours costs 4 reads a day, or 4
reads and at most 4 writes with push.

### `frequency_unlisted`

Atlas warns `frequency_unlisted` when a heartbeat's frequency is more than 3 kHz from every
channel **Atlas** lists for the gateway. Atlas decides that from its own list, so a channel that
is only in your config (shown as `local` / **local only**) still gets the warning: push it
(`channels push`), or add it on the website. The beacon's own matching (which modem it reports)
uses the merged list.
