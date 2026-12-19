# CCXT Playground

## Local trading data after migration

Use `start-trading.cmd` at the repository root. The launcher reads environment files from `apps/trading` and `apps/trading/frontend`. Existing process variables take precedence.

Local runtime files are rooted at `apps/trading`. The launcher and backend do not search other installations for settings.

| Path | Contents |
| --- | --- |
| `data/monitor.sqlite` | Trading history, orders, position state, strategy settings and alerts |
| `data/monitor.candles.sqlite` | Minute and hourly candles |
| `config/binance-account.json`, `config/dingtalk.json` | Private account and notification settings |
| `logs/` | Strategy logs, including `market-spike.log` |
| `.cache/holders/`, `.cache/unlocks/` | Regenerable market research caches |
| `backups/` | Local recovery copies, including sensitive credentials |

Stop all instances before migration or recovery. Back up both databases with SQLite's backup API and preserve the configuration files. For a raw offline copy, retain each database with its matching WAL and shared memory files. Never mix those files across snapshots. To restore, set aside the current data directory, restore both verified snapshots to an empty data directory and restore the matching credentials. Check database integrity, open trades and the automatic trading switch before restarting. Keep backups private and outside version control.

Relative `PLAYGROUND_MONITOR_DB` paths resolve against the application root. Absolute paths remain unchanged. A custom database such as `demo/test.sqlite` uses `demo/test.binance-account.json` and `demo/test.candles.sqlite` so that separate databases keep separate accounts.

## Playground

An online IDE that runs [CCXT](https://github.com/ccxt/ccxt) against **live public
exchange endpoints** in multiple languages, with an AI assistant that writes the
code for you.

- **Languages:** TypeScript, Python, PHP, **Go**, **C#** and **Java** all run
  in the playground. The AI assistant writes code for all six.
  - TypeScript runs natively on Node (`--experimental-transform-types`, no tsc) — so
    `enum`/`namespace`/parameter properties work, but types are erased, not checked.
  - Go (~2–3s/run), C# (~3–4s/run) and Java (~1s/run) compile each run, but only
    the user's file recompiles against a pre-resolved ccxt, so they stay fast.
- **Editor:** Monaco (the VS Code editor) with syntax highlighting per language,
  and **CCXT IntelliSense for TypeScript** — `exchange.` autocompletes every unified
  method with signatures and JSDoc. This uses Monaco's built-in TypeScript
  service (no language server): `/api/ccxt-types` serves CCXT's base `.d.ts`
  files plus a synthetic module entry typing each exchange as `Exchange`, which
  the editor loads via `addExtraLib` (`components/Editor.tsx`). Semantic
  autocomplete for Python/PHP/Go/C#/Java would require a real LSP per language.
- **Execution:** a backend executor spawns the real interpreter for each language
  using a pinned CCXT install, so you get real responses from real exchanges.
- **AI assistant:** streamed from the chat-completions endpoint in
  `PLAYGROUND_AI_URL`; every code answer covers all six languages at once — the
  sidebar shows **only** the language tab you have selected (Insert ready as soon
  as that block finishes streaming). One Insert files that tab immediately; the
  other languages fill their editor buffers silently in the background. The
  playground holds no inference credential: it posts `{stream, messages}` and
  streams the reply back, so the endpoint owns the backend and its keys.

## Quick start

On Windows, double-click `start-trading.cmd` at the repository root. It
requires Node.js 24 or later with npm for the first dependency installation.
You can also extract the Windows Node.js ZIP so that `node.exe` and
`node_modules/npm` are directly under `apps/trading/frontend/runtime/node`.
When the server is ready, open <http://127.0.0.1:3000/>. Use
`start-trading.cmd 3001` for a different web port. The older `rust` argument
also starts the Rust service.

### Rust market backend

On Windows x64 the launcher first looks for
`apps/trading/backend/bin/win32-x64/playground-market-service.exe`.
The release executable embeds its Rust and C runtime dependencies. A matching
binary also works with the `monitor` command. A source checkout automatically
builds the backend when the executable is missing or its Rust sources or bundled
data snapshots are newer. This uses a current stable Rust toolchain and Windows
C/C++ build tools. Set `PLAYGROUND_BUILD_RUST=1` before launching to force the
source build. When the workspace toolchain and Cargo cache are installed under
`tmp/playground-rustup` and `tmp/playground-cargo`, the Windows launcher uses
them. Set `RUSTUP_TOOLCHAIN` to select a different installed toolchain.

To produce a Windows x64 release from the repository root with PowerShell:

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release --locked --target x86_64-pc-windows-msvc --manifest-path apps/trading/backend/Cargo.toml
New-Item -ItemType Directory -Force apps/trading/backend/bin/win32-x64 | Out-Null
Copy-Item apps/trading/backend/target/x86_64-pc-windows-msvc/release/playground-market-service.exe apps/trading/backend/bin/win32-x64/
```

The launcher assigns Rust an available loopback port and passes its address
and a fresh internal token to Next.js. It reuses existing SQLite monitoring
records and DingTalk settings. Stop any monitor from an earlier version before
starting the Rust service against the same database.

You can also run the services separately from `apps/trading`. Set
`PLAYGROUND_LOCAL_SETTINGS=1` and the same `PLAYGROUND_MARKET_SERVICE_TOKEN`
for both processes. Generate the token with
`node -e "console.log(require('node:crypto').randomBytes(32).toString('hex'))"`
and keep it in the server environment. Run
`cargo run --locked --manifest-path backend/Cargo.toml` in one terminal.
In the other, set `PLAYGROUND_MARKET_SERVICE_URL=http://127.0.0.1:3101` and run
`npm --prefix frontend run dev -- --hostname 127.0.0.1`. If Node uses an HTTP proxy, include
`127.0.0.1` in its `NO_PROXY` list. The Rust service reads `HTTPS_PROXY`,
`PLAYGROUND_MONITOR_DB`, and DingTalk environment values from its own process.
The live Binance stream supports direct TLS and unauthenticated HTTP CONNECT
proxies, including the Windows system proxy used by the launcher.

Next.js forwards market API requests and strategy notifications to Rust. The
Rust service handles market directories,
quotes, order books, funding, volume, alert context, liquidation risk, market
caps, token fundamentals, holder research, and the background strategy monitor.
The Binance USDⓈ-M REST requests use the repository's CCXT Rust SDK. The
background monitor reads the original public mini-ticker frames over Tokio.
Market APIs return HTTP 503 when the Rust service is unavailable or its URL
is missing. Next.js serves the browser interface and multi-language code
runner.

In development, source changes are applied by Fast Refresh. Development
uses `.next-dev` and production builds use `.next`, so running a production
build does not overwrite assets served by the development server.

```bash
cd apps/trading
npm --prefix frontend ci
npm --prefix frontend run setup-runtimes        # optional but recommended (see below)
cp .env.example .env.local    # set PLAYGROUND_AI_URL for the AI panel
node scripts/start-rust-markets.mjs  # http://127.0.0.1:3000
```

The local homepage lists crypto assets with an active USDT-margined perpetual
contract on Binance. Binance and OKX market directories use exchange metadata to
exclude stock, index, commodity, and other non-crypto markets. Select a coin and
switch platforms to view its USDT-quoted pairs across Binance and OKX. The USDT filter also
applies to Binance Alpha. Markets with multiple pairs offer a pair selector.
Alpha pairs are grouped by coin symbol and include their Binance ID and,
when available, their chain and token address to distinguish same-name tokens.

The price movement monitor stores its DingTalk notification preference separately
from price monitoring. The monitor watches the Binance USDT perpetual crypto
directory shared with coin research. Both sections count each coin once,
including when a coin has several contracts.

The contract market-cap API starts with one bulk request to the Binance website's market
catalog and matches its circulating market caps to the USDⓈ-M contract
directory. For missing assets it shares the overview's CoinGecko and
CoinMarketCap sources, matching CoinMarketCap batch quotes by slug and
symbol. It then checks remaining assets in batches of individual requests.
Partial results refresh sooner to continue coverage.
If neither source provides a usable market cap, compatible contracts can
use an estimate from Binance's open-interest snapshot and circulating supply.
The token overview displays current circulating and maximum-supply market
caps once per asset.

Research shows the Binance long/short liquidation risk chart. The snapshot
API at GET /api/markets/liquidations?symbol=JCTUSDT returns price bands and
their openInterestShare and riskLevel. The chart grades modeled position
concentration if the mark price reaches each band. It exposes the price
bounds, direction, mark price and snapshot coverage. The API also retains
the modeled band notional fields for strategy calculations.

Live estimates allocate new positions across 1x, 2x,
3x, 4x, 5x, 7x, 10x, 20x, and 50x. They read the Binance public leverage
and margin schedule and use `binance-position-calibrated-2026-11-20`. A contract
with a maximum below 50x receives the 50x
weight at 20x. If its maximum is below 20x, all weight above that maximum
is assigned to the maximum.
The server fetches
the full public table in one request and caches validated schedules by symbol
for one hour. When a refresh fails or omits a symbol, its last validated
schedule can be used for up to 24 hours from its fetch time. A new estimate
requires a complete exchange schedule. Trigger prices use the maintenance rate and deduction
for the modeled account notional at the trigger. Representative entry
notionals are twice the first bracket cap, limited to 95% of the largest cap
permitted at that leverage.
The model prefers the longest complete 360-, 180-, 60-, or 30-day
CoinGecko daily circulating market-cap window and can use a complete 30- or
7-day Binance/CMC window as a fallback.
Contracts listed on Binance for less than 30 days can use available
post-listing daily samples. The cap bands have upper bounds of USD 30M,
200M, 1B, 4.5B, 15B, and 45B, with the last band starting at 45B. The factors
from lowest to highest are 0.4681, 0.6029, 0.7765, 1.0000, 1.2879, 1.6586,
and 2.1361. Without market cap history, BTCUSDT and ETHUSDT use the highest band
and other contracts use the neutral band (1.0000).

At each modelled opening, count five-minute mark-price candles in the previous
24 hours whose range (high minus low, divided by open) strictly exceeds each
of 0.5%, 1%, 2%, 4%, and 8%. Use the highest threshold exceeded by at least five
of the 288 completed candles. Levels 1 to 6 use factors of 1.0000, 0.6970,
0.4858, 0.3386, 0.2360, and 0.1645. The level falls as qualifying candles leave the
rolling window. Level 1 (1.00) applies if no threshold
qualifies or the window is incomplete. Once opened, each modeled cohort keeps
its leverage. The latest `leverageWeighting` describes newly opened positions.
The API exposes the market-cap, volatility, and combined factors, and the
panel shows the current long and short weights and effective margin rates.

The table gives the starting allocations at a combined factor of 1.

| Position side | 1x | 2x | 3x | 4x | 5x | 7x | 10x | 20x | 50x |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Long | 65.3934% | 20.9614% | 5.7870% | 3.2557% | 0.1497% | 0.0050% | 3.0976% | 0.7774% | 0.5728% |
| Short | 50.4771% | 40.1545% | 2.9852% | 5.8738% | 0.2741% | 0.0050% | 0.0050% | 0.0050% | 0.2202% |
| Effective margin at 0.5% maintenance | 100.00% | 64.85% | 43.18% | 32.35% | 20.00% | 14.29% | 10.00% | 3.65% | 1.55% |

Multiply the 5x, 7x, 10x, 20x, and 50x base weights by the product of the
market-cap and volatility factors. The remainder goes to 1x through 4x in
order, using 68.5483%, 21.9727%, 6.0662%, and 3.4128% for longs and
50.7355%, 40.3601%, 3.0005%, and 5.9039% for shorts.
Each allocation creates one modeled cohort for its side, entry and leverage.
For each leverage after fallback, derive an effective maintenance rate from the
Binance bracket rate minus its deduction divided by the representative notional.
The effective margin rate adds a calibrated multiple of the buffer between that
rate and `1 / leverage`. The multipliers for 1x through 4x, above 4x through 10x,
and above 10x are 1.30, 1.00, and 0.70. The 1x rate is capped at 100%.
The model multiplies entry price by the effective margin rate to get margin per
unit. Individual account balances, deposit timing, and fees are outside the inputs.
The reconstruction starts with no modeled positions. The first observed open
interest is the baseline for measuring changes; existing positions at that
point are not assigned entry or liquidation prices. The model adds positions
from later net increases and estimated turnover. Net increases use the
five-minute mark close as the entry proxy.
Nonpositive liquidation prices are excluded from price bands.
`positionAddScenario` assigns up to 20% of a positive open-interest change
per side to one-time adds to surviving cohorts. A cohort must have closed at
least halfway from its entry to its liquidation price. The added tranche uses
the same leverage and effective margin rate. The model assigns size only where
the combined liquidation price moves farther from the mark, with a cap of 25%
of each eligible cohort's surviving size. It deducts allocated size from the
same-side quantity available for new cohorts. This is an uncalibrated scenario.
The model removes levels crossed by the mark after formation and uses regular
contract candle volume to estimate position exits and replacements. After
accounting for the absolute net open-interest change, it assigns 50% of the
remaining volume equally to offsetting double opens and double closes. The
rest is single-side turnover.
For rising candles, 65% of single-side turnover is assigned to long exits
and 35% to short exits. Falling candles reverse those shares. Flat candles,
or candles without a verified open, use equal shares. Single-side turnover
uses the contract's five-minute volume-weighted average trade price for new
entries, computed as quote volume divided by base volume. It falls back to the
mark close if the average is unavailable. Net OI increases and replacements
from offsetting double opens use the mark close. For each side, offsetting
double closes and single-side turnover apply exponential retention to the
stock remaining after the net OI reduction, with mean open interest as the
rate denominator.
Cohorts crossed earlier in the candle are removed first. Their quantities
offset same-side net OI reductions, then offsetting double closes, then
single-side turnover. Net OI reductions exit profitable cohorts proportionally,
then other eligible and unidentified starting stock proportionally. Losing
positions whose mark close moves at least halfway toward
their liquidation trigger are used last for net reductions.
For each side, the remaining exit quantity from offsetting double closes and
turnover is split in a 60/30/9/1 ratio. The 60% share favors smaller absolute
moves from entry, with
greater distance from the liquidation trigger as a tie-breaker. The 30% share
uses unidentified starting stock first, then the earliest opening times among
cohorts eligible for the main allocation. Equal opening times favor greater
distance from liquidation. The 9% share goes to the positions with the highest
positive returns first. The 60% and 9% allocations use a reference price that blends
mark close and trade VWAP by the respective remaining double-close and turnover
exit quantities. The 1% share is allocated proportionally across near-liquidation
losing positions. Unfilled 30%, 9%, and 1% shares go to the 60% allocation. If
that allocation exhausts eligible modeled positions, it uses unidentified starting stock and
then remaining near-liquidation positions proportionally. These exits retain the
trigger and collateral of surviving positions. `positionExitScenario` records
these model parameters in live and replay responses.
Gross turnover can exceed endpoint open interest because a position can change
hands repeatedly. Estimated surviving new exposure enters the model at the
next candle boundary. If reported volume is below the absolute net open-interest change, the
model uses only the net open-interest update.
Each band is 1% of the current mark price. Divide the sum of its modeled
position quantities by the latest open interest on the same side. Shares
of at least 6% are extreme risk, 3% to below 6% are high risk, 0.25% to below
3% are elevated, and other occupied bands are low risk. The chart refreshes about once a
minute. Every high- and extreme-risk band can be selected in the list, which shows up
to three entries per side at a time and scrolls for the rest.
The grades express modeled exposure conditional on price reaching the band.
The coverage field divides each side’s charted quantity by the same open
interest, showing the nonnegative remainder as unassigned.

The live estimate requires a full 24-hour window of five-minute open interest,
mark candles, and contract volume. For contracts listed within that window,
it starts at the first published open-interest point after listing. Missing
data inside the required range causes the estimate to fail. Earlier mark
candles supply volatility inputs for the positions opened near the start.

Opening a contract’s risk chart also subscribes to Binance USDⓈ-M Futures
at `/market/ws/<symbol>@forceOrder`. The panel sums completed orders with
positive filled quantity by exchange trade time in five-minute windows.
A SELL is a long liquidation, and a BUY is a short liquidation. Each
reported amount is average fill price times cumulative filled quantity.

The model uses the latest snapshot received by the window's opening time,
with market data no more than three minutes old. After the mark candle
closes, its low triggers long positions and its high triggers short
positions. The model sums each reached position's quantity times its
liquidation price. The table shows both sides, their total, the difference
from Binance, and the relative error where the reported amount is positive.
The public stream is sampled. The table labels partial coverage and
withholds differences when a window lacks a prior snapshot or continuous
stream coverage. Each visit starts a new in-memory session with up to 48
closed windows. A closed connection retries automatically.

The earlier `binance-swolecharts-2026-11-19` profile used tiers up to 100x.
Its calibration fitted 47 contracts using the seven days
ending November 12 at 11:00 UTC. The following seven days were held out.
On 82 contracts with comparable observations, the median absolute percentage
error of the seven-day total fell from 85.5% to 64.0%. The new estimate was
closer for 65 contracts. The pooled total moved from 3.0% below the reference
to 12.7% above it. For the 35 contracts excluded from training, the median
error fell from 86.0% to 67.6%. Weight normalization and leverage ceilings
were verified for the 764 active Binance USDT perpetuals. The SwoleCharts
market directory matched 521 of those contracts at capture time.
[SwoleCharts API documentation](https://swolecharts.com/developers)

The seven-day amount figures above apply to that earlier profile. An earlier
alert score was fitted on the first four days of the November 12–19 replay
using five contracts. On the last three days across six contracts, including
BTC, mean average precision by contract, direction and day rose from 16.8%
to 20.9%. Using the same conservative price confirmation, the previous score
confirmed zero alerts and the fitted score confirmed 29, of which 24 fell
in a Swolecharts event interval. This covered 24 of 891 recorded event intervals.

Token details read supply limits, locked balances, and release records from
`frontend/lib/coin-unlock-snapshot.json`. The importer matches sources to perpetual
contracts using CoinGecko's contract identities. It combines CoinMarketCap
with reviewed project data, including Binance Research supply figures and
reviewed public schedules for INIT, ARB, and AGT. Binance's spot unlock calendar republishes
CoinMarketCap data, so it counts as the same source.
Verified mappings in `frontend/lib/coin-source-aliases.json` link CoinGecko IDs to their
CoinMarketCap slugs when they differ, such as `lombard-protocol` and `lombard`
for BARD. After updating the mappings, existing incomplete cache entries are
eligible for a fresh lookup immediately.
The API's `tokenomics` field includes up to three future releases, their
allocation breakdowns and supply percentages, and explicit coverage states.
If those releases contain no cliff unlock, `nextCliff` exposes the next
available cliff separately. `recentUnlocks` lists up to two past releases
in reverse chronological order, with the same allocation and percentage fields.
The page shows their allocation details and valuations at the current price.
Percentages use maximum supply where available, otherwise the snapshot's
total supply. Events derived from cumulative vesting curves carry
`timeKind: "interval-estimate"` and `periodStart`, so consumers can distinguish
release intervals from dated scheduled events. Completed intervals are dated
by their end time. Past scheduled events reflect source schedules. The page shows
the import time and keeps recent releases from earlier snapshots.
It reads the bundled snapshot and
the per-contract files in `.cache/unlocks/` before requesting schedules.
Missing coverage, expired events, and incomplete allocations trigger a lookup
for that contract only. Complete records are also rechecked after 24 hours.
Mixed cliff and linear totals are split only when the provider's allocation
amounts account for the entire event. A locked amount above its supply basis
is displayed as unverified.
Successful and partial results are written atomically. If a source still
lacks information or is unavailable, the app keeps the saved data and waits
six hours before trying again. Live market prices use their own cache.

Bitcoin uses the protocol parameters in `frontend/lib/coin-issuance-rules.json` and a
saved Blockstream height to calculate block subsidy, estimated daily issuance,
and the next halving height and estimated date. These are issuance estimates,
not a fixed daily vesting schedule. Total market cap is estimated as current
price multiplied by maximum supply. Explicitly unlimited supply is labeled
unlimited; unknown supply limits remain unknown.
ETH's separately configured staking rules describe validator issuance and
base-fee burning, with no fixed halving schedule. Its variable daily issuance,
burn, and net issuance stay null until a verified daily snapshot is supplied.

Set `DEFILLAMA_API_KEY` (API plan) and/or `TOKENOMIST_API_KEY` (a plan with
future unlock coverage) to import live cliff unlocks from either provider.
Each source can fail independently. The importer compares dates by UTC day
and release type, prefers an amount supported by more providers within 1%,
and otherwise prefers DefiLlama, then Tokenomist, then CoinMarketCap.
The event details show the other amounts when comparable. Linear estimates
and cliff events use different release definitions and are never added
together. Reviewed public records apply only to the listed tokens.

To refresh the snapshot manually, run `node scripts/refresh-unlock-snapshot.mjs`
from `apps/trading` with curl available. If your network needs a proxy, set
`HTTPS_PROXY` in the shell first. Refresh after a displayed event passes to
import later events and update locked balances and the Bitcoin height.
The importer replaces the file after downloading and matching token details,
preserving previously saved records for individual sources that fail.
Restart the server if it does not pick up the new file.
Use `--missing-only` to fill missing token records or
`--contracts=BTCUSDT,SUIUSDT` to refresh selected contracts while preserving
the rest of the snapshot. Cross-source slug aliases live in
`frontend/lib/coin-source-aliases.json` and still require matching token symbols.

The token-details panel can fetch the largest 200 on-chain holder addresses
on demand. Each address's share and the combined share use the same total
market cap as the token details. The current price cancels out, so the share
is the holder's token balance divided by maximum supply. For coins with
unlimited supply, shares use circulating market cap and the panel labels
that basis. Coins whose supply limit is unknown still show balances.
Results identify the chain and
contract, since a single-chain address list is not a global holder census.
Exchange, custody, vesting, burn, and contract addresses remain included.
Unsupported chains and incomplete rankings are labeled explicitly.
Contract addresses can come from either verified CoinMarketCap or CoinGecko
metadata. A supported primary contract is preferred when CoinGecko identifies
one. An alternate verified chain can provide a single-chain snapshot when the
preferred source is unavailable. Blockscout also covers Polygon and Gnosis.
Successful snapshots are cached for six hours in memory and in the ignored
`.cache/holders/` directory. Native ETH uses Ethereum's address list.
XRP uses XRPSCAN's nightly list with balances including escrow. TRX uses
TRONSCAN's top accounts with total balances including staked/unstaking amounts.
BNB Smart Chain tokens use Binplorer's exact base-unit balances. The public
endpoint covers up to 100 holders and the panel labels that result as partial.
Set the server-side `BINPLORER_API_KEY` to a Binplorer personal key to request 200.
BTC uses CoinLore's free top-100 page, explicitly labeled as partial and
approximate because the displayed balances are rounded. The BTC snapshot
uses the same six-hour cache. Other native chains without a verified source
show a coverage message.

The perpetual market details show the latest settled funding rate, the
exchange's estimate for the upcoming settlement, and up to 12 previous
settlements. Strategies can reuse `getMarketFundingRates(pair)` or call
`GET /api/markets/funding-rates?exchange=binance&symbol=BTCUSDT`.
OKX uses its instrument ID, such as `BTC-USDT-SWAP`. `previous` is the first
entry in newest-first `history`. `next` is the upcoming estimate. Each
entry has a decimal `rate` (0.0001 means 0.01%) and millisecond `time`.
The server shares snapshots by exchange and contract for up to 30 seconds.

Perpetual order-book snapshots are available through
`GET /api/markets/order-book?exchange=binance&symbol=BTCUSDT`
or the corresponding OKX instrument ID. Price levels contain a USDT price
and base-asset quantity, including converted OKX contract quantities.
The market page refreshes depth about every five seconds, requesting up to
1,000 levels per side from Binance and 5,000 from OKX. The table shows the
first 1,000 levels per side in ten groups of 100 with each group's price
range and quoted notional.

The app refreshes the lists every 15 seconds and also reacts to Binance
futures `!contractInfo` notifications. Futures and spot show taker buy
and sell turnover. Alpha shows total turnover because its public trade
direction field is deprecated. The 5-second, 30-second, and 1-minute
windows refresh every second from live trades. The 5-minute, 1-hour,
24-hour, and 7-day windows refresh after each closed minute.
OKX shows taker buy and sell turnover from live trades for short windows.
Until live trades cover a full minute, the one-minute row shows the last
closed candle's quote turnover. Longer perpetual windows use OKX's completed
contract taker-volume periods and show each window's cutoff. Longer spot
windows fill in as the live stream covers each full window. Confirmed candle
totals are available while directional data is missing.

The perpetual turnover panel shows the selected exchange's volume multiple to
two decimal places. It divides the most recent completed UTC day's quote volume
by the mean of up to 180 preceding full trading days. The server caches a valid
multiple until the next UTC day.

Use the price monitor embedded in the market page to watch listed Binance
USDT perpetual contracts, excluding BTCUSDT and ETHUSDT. **账号设置**, **异动上涨监控策略**, **告警记录**,
and **下单记录** start collapsed and each remembers its last
expanded or collapsed state in the same browser. Monitoring starts off by default.
Confirm the prompt after switching the strategy on or off. Turning it off
closes the price stream and cancels pending checks.
On Windows, run `start-trading.cmd` and open the local market page. Use
**异动上涨监控策略 → 启用策略** to start or stop monitoring. The Rust backend
saves that choice and monitors with the same rule after the webpage or browser
closes, as long as the launcher is running. When you reopen the page, it shows
the saved state. A later launch also reads the saved rule. On the public
Playground, keep the market page open for browser-based monitoring.

The **交易策略 → 运行状态** panel polls the Rust health endpoint and shows its
last successful response. The monitor shows **运行中 · 后台** after the worker
reports a fresh quote for a monitored contract. To configure automatic orders,
open **异动上涨监控策略 → 自动下单**. If the
web page loses contact with Rust, it reports the backend strategy status as
unknown until it can read it again.

Set the window in whole seconds (10 to 300, default 30) and the upward
threshold (2% to 100%, default 5%). A rule that previously monitored only
downward moves uses the default upward threshold. The first trigger compares
the latest price with the lowest price in the short window.
The local monitor uses the exchange's event timestamps. In browser mode, the
monitor samples the latest received price once per second.
The first price trigger fixes the original reference price for that symbol.
The observation period starts when the first alert is confirmed and defaults
to 15 minutes. Level 1 uses the original reference times (1 + initial rise).
Each subsequent level compounds from the previous theoretical price at the
observation step (default 3%). With a reference of 100 and an initial rise of
5%, the first three levels are 105, 108.15 and 111.3945. Even the first quote
can cross several levels. Only the highest reached level is reported, and
overshoots never reset the base. Each upgrade restarts the observation period. For a 15-minute period, a first alert confirmed at 10:00 and an upgrade
at 10:10 move the deadline to 10:25.
A retracement does not restart a series. A new short window starts only after
the observation period expires and the symbol has no active trade.

The local monitor confirms alerts as soon as price crosses the configured threshold.
The first alert reports the level of its initial price trigger. The monitor continues
to check quotes for upgrades during scoring and order submission.
The page keeps the latest 1,000 triggers. In **告警记录**, check individual rows or use **全选** in
the table header to select all currently displayed rows. Choose **删除选中记录**
to remove them from the table. In local monitor mode, older retained records
fill the available slots. Browser mode keeps up to 1,000 triggers locally.
The daily change compares the trigger price with the
opening price of that Beijing calendar day.

On Windows, launch with `start-trading.cmd` and open **交易策略 → 钉钉推送**
on the local market page. Paste the group robot Webhook and, if signing is
enabled, its signing secret. Click **保存并启用**, then **发送测试消息** to check
delivery. On the local settings page, enter up to 500 characters of custom text
or leave the test message field blank to send the default. Then click
**异动上涨监控策略 → 开启钉钉通知** to send trade notifications from the local
backend. Notifications start off by default. The strategy sends a message
after an automatic entry or addition fills, and again after the position is
fully closed, including manual closes. A blank line separates the trade
details from the first alert's level, rise threshold and upgrade threshold.
These thresholds reflect the settings at the start of the round. Older
alerts without a saved upgrade threshold omit it. The next two lines show
the pre-alert trend score alongside the minimum score for adding to the
position, followed by the hourly candle count and price range.
If scoring is still pending, delivery can wait until
five seconds after the first alert. A missing score is shown as **暂无评分**,
distinct from a recorded zero for unavailable history. No additional
market data requests are made. The close message shows estimated
net profit or loss using the same standard fee estimate as the trade history.
If fills are incomplete, the message reports that the result needs verification.
Price alerts appear in **告警记录**. **停止钉钉通知** pauses strategy trade notifications.
Use **暂停推送** or **恢复推送** for the server-wide robot setting.
Existing `DINGTALK_WEBHOOK_URL` and
`DINGTALK_WEBHOOK_SECRET` values act as a fallback until a robot is saved on
the local page. To enable editing when starting the server manually, set `PLAYGROUND_LOCAL_SETTINGS=1`
and bind Next.js to `127.0.0.1`. Browser requests to send notifications
also require local settings mode.
Templates, delivery, and Webhook signing are implemented in the Rust service.
The browser submits typed events using `frontend/lib/strategy-notification-events.ts`.

The local monitor stores its rule, price triggers, alerts and latest DingTalk
delivery attempts in `data/monitor.sqlite`. Set
`PLAYGROUND_MONITOR_DB` to use another database file. An existing local
monitor rule takes precedence. The first local rule can reuse thresholds
and notification preferences previously saved by that browser.
Reconnects retain confirmed series and rebuild short windows for new triggers.
Re-enabling the monitor or changing its price settings starts fresh.
Alerts include the level and Binance's latest available five-minute
all-account long/short ratio and top-trader position ratio at the trigger time.

Failed or rate-limited deliveries retry at most twice. The worker retains 30 days
of history on disk.

### 自动下单与持仓管理

每轮首报确认后立即监控币种并评分，不再预先买入。连接币安账号并开启 **自动下单** 后，评分达到 60 分且本轮未达到过 5 级时，立即尝试一次 1 倍杠杆的 IOC 限价补仓，无需已有仓位。限价为准备下单时的标记价 × 101%，按币安价格步长向下对齐。后续升级沿用首报得分，不重复下单。

**基础补仓金额（USDT）** 最低为 5，沿用原设置字段 `initialNotional`。预算为 `基础补仓金额 × (1 + 0.04 × (评分 − 60))`，受 **最高投入金额（USDT）** 和账户单笔上限约束。最高投入金额不得低于基础补仓金额。按限价计算数量，未成交部分由币安立即取消。

从触发报价的交易所时间起最多有效 8 秒，包含评分时间。行情回到原始参考价或行情连接中断时，本轮补仓资格失效。每次准备送单时重新核对最新成交价和标记价。成交价须高于原始参考价，标记价须高于实际止损触发价。价格无法核对或时间用完时跳过。订单的 `recvWindow` 使用告警剩余有效时间。

告警触发后，后台通过独立只读连接读取 `monitor.candles.sqlite`，同时使用同一数据流中已收到、待批量写入的最新 K 线。北京时间当日开盘价到当前 K 线收盘价下跌至少 11%，或最近 16 根分钟线（含当前未收盘分钟线）从最早一根的开盘价到当前分钟线的最新收盘价下跌至少 7%，都会暂停该合约自动开仓和补仓 1 小时。两条规则独立判断，缺少某条规则所需的 K 线时仍检查另一条。如果没有命中且数据不全，跳过本次补仓，不新增一小时暂停。后续告警再次命中时重新计时。暂停期间仍记录告警，现有仓位按保护单管理。告警详情显示「跌幅保护 · 已暂停开仓」和暂停截止时间，后台随告警保存该时间供重启恢复。

每个本地交易服务允许两个不同合约并行准备和提交补仓。同一合约的交易操作按顺序执行。平仓和止损更新使用独立客户端，所有客户端共用账户限流，开仓前在数据库事务中复核仓位上限。补仓在每次发单前都重新检查策略、时限和暂停状态，包括币安返回时间戳错误 `-1021` 后的重试。补仓还会复核本轮告警级别。

每批补仓按实际成交量分仓。20% 在 **该笔成交均价 ×（1 + 观察期上涨幅度）** 挂限价止盈，成交前由阶梯止损保护。40% 继续使用阶梯止损。其余约 40% 由独立的趋势止损保护。按合约数量步长向下取整固定止盈和趋势仓的数量，取整余量分给阶梯止损。拆分达不到币安最低数量或金额时，相关数量并入阶梯止损。初始止损使用原始参考价。初始保护无法确认时，后台尝试市价平仓。对回执不明确的 IOC，后台按订单标识核对实际成交。

新仓的阶梯止损沿用告警的理论门槛，即使首报跨级也从 1 级逐档确认。已有持仓保留原门槛和上移进度。自首报起，每 30 秒对刚结束的窗口读取币安合约成交。如果最低价高于当前门槛，候选止损为门槛价。如果最低价曾跌破门槛且最后一笔回到门槛或更高，候选止损为窗口最低价。新止损确认覆盖各批需要阶梯保护的剩余数量后才推进到下一级。没有成交、行情获取失败或候选价无法上移时，沿用已有止损。

趋势止损按本轮开仓以来已收盘的 1 分钟标记价最高收盘价计算。候选价为 **最高收盘标记价 ×（1 − 上涨幅度）**，使用首报所用的「上涨幅度」设置。候选价超过当前止损且低于最新标记价时上移。止损单以币安标记价实时触发，趋势仓没有独立持有时限。最高收盘价与处理进度保存在订单记录中，行情缺失时沿用已有保护，恢复后补查分钟线。已有交易继续使用原有分配。

#### 告警评分

首报评分完成后才允许补仓。

本地行情服务启动时，为 **币种深度调研 → 可交易币种** 的全部 Binance 合约后台补齐 **24 根已收盘小时线 + 1 根当前未收盘小时线**，以及 **60 根已收盘分钟线 + 1 根当前未收盘分钟线**。已有的分钟线中包含完整 60 根的小时可直接汇总复用。Binance `@kline_1h` 和 `@kline_1m` 的收盘数据存入 `monitor.candles.sqlite`。当前小时和当前分钟的 OHLC 由对应的 WebSocket 持续更新，每 5 秒批量写入 `candle_1h_live` 和 `candle_1m_live`，每张表每币保留一条。后台 REST 补齐上述预热范围内的缺口。本地已收到的分钟线继续按原保留周期清理。

后端重启时，只有取得监控租约的实例会关闭异动上涨监控。页面显示两种周期都已补齐的币种数，全部可交易币种满足预热条件后才允许手动启用。上市历史不足的合约也需要满足这一条件。可交易币种名单变更后重新核对预热进度，期间仍可关闭策略或自动下单。

评分回看不超过 24 小时时，首报读取已收盘的小时线缓存。整点缺少刚收盘的小时线时，评分最多等到整点后 1.5 秒。缓存仍有缺口时按历史数据不足计 0 分。超过 24 小时的回看仍使用 Binance REST 小时线。

- **异动前长线走势 100 分**。策略关注横盘后上涨。使用首报触发时设定的 **上涨幅度（2%–100%）**，取首报所在小时之前的 **n 根完整小时线**。在 **自动下单** 中设置 n，默认 12 根。
  - **异动前横盘幅度**为 `(小时线最高价 − 小时线最低价) ÷ 小时线最低价`。
  - **评分**为 `MAX(0, 100 − CEIL(MAX(0, 横盘幅度 ÷ 上涨幅度 − 1) ÷ 5%))`。振幅小于或等于设定上涨幅度时得 100 分。超出部分按上涨幅度的 5% 为一步扣 1 分，步数向上取整，最低得 0 分。
  - 上涨幅度设为 4% 时，横盘幅度为 3%、5%、9% 分别得 100、95、75 分。
  - 只在首报计算并保存。升级沿用首报的区间、振幅和分数。历史行情不足或获取失败时计 0 分。历史告警保留当时的总分。

自动下单默认关闭。登录或登出后需要重新开启。策略运行期间无法登出币安账号。切换账号前先停止策略，并结束进行中的策略交易。
开仓提交受账号风控约束，订单按提交时校准后的交易时间签名。币安明确返回 `-1021` 时，交易客户端重新校准并最多重试一次。
点击 **告警记录 → 评分** 可查看长线走势得分和首报告警的 IOC 状态。已提交的交易可在 **下单记录** 查看。

#### 异动告警与评分日志

运行 `start-trading.cmd` 时，异动策略会追加写入 `apps/trading/logs/market-spike.log`。
启动窗口会显示实际路径。可用 `PLAYGROUND_SPIKE_LOG` 覆盖，相对路径从 `apps/trading` 解析。

日志每行是一条 JSON 记录，时间显示为北京时间。按 `alertId` 找到首报或升级告警，再用 `symbol` 和 `triggerAtMs` 关联各取数阶段。
`alert_confirmed.details.alert` 记录触发价格、参考价格和阈值。评分结束时，
`evaluation.details.result.score` 保存长线走势评分，`result.metrics.marketState` 保存小时线统计及取数结果。
`ioc_entry` 记录首报 IOC 的限价、预算和提交结果。
已取得的指标会保存在评分记录。用 `issue.reason` 和 `issue.details` 定位取数失败原因，
例如小时线条数不足、接口限频、超时或任务未进入队列。
SQLite 告警记录也保存评分和已汇总的指标，升级告警会沿用首报行情指标及取数结果。
告警列表分别显示评分取数失败和 IOC 下单结果。
下单记录和告警列表直接显示失败原因。补仓提交前因缺少成交价、触及止损价或超过时限而跳过时，显示「已跳过开仓」。
合约列表明确标记为 `PENDING_TRADING` 时，缺价提示会说明尚未开放交易。缺少明确状态时，列表和详情会列出合约未开放、暂无成交、价格为空或异常等可能原因，保留当时的原始错误。
限价越界时，记录会列出已知的下单价和币安返回的价格边界。展开详情可核对原始错误和错误码。
若请求超时且成交结果待确认，请先核对交易所订单及持仓，避免重复提交。

`wait_public_rest_client` 记录等待客户端的时间，`public_rest_request` 记录调用公开接口的耗时和错误类型。
告警确认记录包含排队的评估任务数。最后的 `evaluation.details.result.phase` 和 `issue` 可定位跳过的阶段和原因。

`durationMs` 是当前阶段的耗时，`elapsedSinceTriggerMs` 是从告警触发到当前日志事件的毫秒数。
可查看价格触发、告警确认、评分和 IOC 路径中的风控查询、交易锁、杠杆设置及限频等待。
`binance_create_order` 的 `started` 表示本地开始调用下单接口，`acknowledged` 表示收到币安回执，
`rejected` 表示提交被拒绝，`uncertain` 表示提交结果需核对。
拒单记录包含下单环境（模拟盘或实盘）、币安错误码和原始说明。
日志也记录启动时的时钟偏差和安全的交易关联标识，便于和告警、下单记录对照。

分批止盈后调整止损数量、上移阶梯或趋势止损时，后台先挂新止损，确认订单编号、方向、数量和触发价后再撤旧单。新单被拒时保留仍能覆盖剩余数量的旧单，后续巡检重试。回执不明时先按客户订单编号核对，避免重复提交。没有可用止损兜底时，仍按原流程尝试市价平仓。

新旧止损短暂并存时，两单都有可能触发。旧单撤销失败会显示提示，后台优先重试撤单。确认同批同类止损已触发时，会尝试撤销另一张止损。旧单数量偏大或有重复止损时，不允许补仓。阶梯止损换单完成前不推进级别。

当前账户进行中的交易可使用 **市价平仓** 按钮。双向持仓每次市价平仓的数量上限取交易所同方向持仓和本策略剩余数量的较小值。策略剩余数量按累计开仓量扣除已知出场成交量计算，同一订单的推送和查询结果只计一次。已收到市价单回执但成交数量尚未确认时，等待原有成交核对流程，不重复提交。策略仓位已全部平掉后，不会继续平掉同方向的额外仓位。
按仓位整体管理的旧交易可打开 **管理持仓**，输入限价提交 **限价平多** 或 **限价平空**，数量取币安当前的剩余策略仓位。
同笔持仓可有一张限价平仓单，页面显示部分成交数量，并可撤销剩余挂单。
止损和止盈可按 USDT 触发价分别调整。多仓止损须低于标记价，止盈须高于标记价，空仓方向相反。
条件单由币安按标记价触发，平掉对应方向的剩余仓位，包含已部分成交的限价平仓场景。
替换条件单时，系统确认新单后撤销旧单。修改两项时，每次获交易所确认的修改立即保存。
在 **下单记录** 可搜索交易对、按状态和账户筛选，结果每页显示 10 条。
点击 **详情** 可查看策略、止损止盈、开仓和平仓手续费及订单明细。
下单记录和评分详情会把常见币安错误码显示为中文原因，并保留原始错误。开仓被拒时，下单记录显示失败时间和计划数量、金额。IOC 接受后未成交的记录显示为 **未成交**。
可勾选单条记录，或跨页全选符合筛选条件的已结束记录后删除。更改筛选条件会清除勾选。
开仓中、持仓中和平仓中的记录会保留。删除只作用于本地交易记录。
下单记录按币安返回的实际成交数量和成交额显示开、平仓均价及净盈亏。
**盈亏统计** 默认合并本地保留的全部策略、日期、模拟盘和实盘记录，包含其他页。按策略、账户、北京时间开仓日期（含首尾两天）、交易对或状态筛选时，统计与列表同步更新。「清空筛选」恢复全部。账户后缀由本地 API 密钥指纹派生，更换密钥会分组显示。缺失标识的历史记录归入相应模式的「无账户标识」。
累计盈利与累计亏损分别汇总每笔交易扣费后已实现净盈亏的正值和负值，二者相加为已实现净盈亏。已实现净盈亏合计完整平仓及部分平仓中可核对的成交，开平仓各按 0.05% 估算手续费，不含浮动盈亏和资金费。胜率为盈利笔数除以已完整核对的平仓笔数，含持平交易。未成交、跳过和未核实的金额不按零盈亏处理。删除本地记录后统计随之变化。
持仓核对告警在盈亏统计区和单笔详情展示最近一次异常的北京时间、本地应剩数量、币安返回数量和差额。查询失败时显示未取得，旧告警无快照时不推算币安数量。后台核对一致后自动清除该项提示，其他交易错误单独保留。
服务每页返回 100 条，页面单独加载其余历史，未加载完整时暂不显示合计。
同一交易对在观察期内或有开仓中、持仓中、平仓中记录时只允许升级，跌回参考价也不会重开。每次升级重新计时。后台保存各币最近一轮的核对信息，重启后沿用原始参考价和级别。持仓缺少可恢复的轮次时只阻止新首报。
告警列表按交易对和轮次合并，显示最高级别及其触发日期。详情可展开历史级别。删除所选轮次会一并删除其首报与升级记录，不解除观察限制。没有轮次标识的旧记录单独显示。
下单详情、告警详情和关联记录均可拖动标题栏，双击标题栏居中，按 Esc 关闭。
告警和下单记录都支持按交易对和北京时间日期筛选。告警可按级别、关联交易和进行中状态筛选，全选只作用于当前筛选结果。
点击下单记录的「关联告警」查看本轮首报及升级，或从告警点击「查看下单」。关联按交易编号或同一交易对的轮次匹配，仅限当前载入的记录。
阶梯与趋势止损可以在告警没有升级时独立上移。展开各批次的调整次数可查看挂单时间和价格。

展开 **详情 → 订单明细** 可以按首单和补仓查看成交、分批止盈、止损平仓、止损价变化和已实现净盈亏。补仓显示首报告警时间、级别、长线走势评分与触发门槛。旧记录在对应告警仍可查时补充显示评分。
已关联补仓的止损、止盈按该笔实际成交计算。整仓平仓成交量核对齐全后，按各笔剩余数量比例分摊成交额。部分平仓仅计入已匹配的成交，并按平仓数量分摊开仓手续费。
两侧手续费分别按普通用户 Taker 费率 0.05% 估算，净盈亏不计资金费。
止损止盈触发后按实际订单查询成交，缺少可核实成交数据时显示空值。

本机页面的 **交易策略 → 账号设置** 集中配置钉钉机器人和币安账户。
币安账户只提供模拟盘和实盘登录。登录时核对 API Key 和双向持仓设置；
已登录时须先登出才能登录其他账号。有进行中的策略交易时须先结束交易才能登出。
凭据以本机 JSON 文件保存，默认路径为 `config/binance-account.json`
（相对于本文开头所述的数据根目录），自定义数据库时会随数据库路径变化。页面不回读凭据。
文件内容未加密，Unix 下新文件权限为 `0600`，Windows 使用目录的文件访问权限。
登出会用无凭据的状态替换该文件。仅当该文件不存在时使用以下环境变量作为后备配置：

| 取值 | 含义 | 需要的环境变量 |
| --- | --- | --- |
| `off`（默认） | 不下单 | 无 |
| `demo` | 币安模拟盘 Demo Trading（`demo-fapi.binance.com`） | `BINANCE_DEMO_API_KEY`、`BINANCE_DEMO_API_SECRET`（在 demo.binance.com 创建） |
| `live` | 币安实盘 | `BINANCE_API_KEY`、`BINANCE_API_SECRET`，以及 `PLAYGROUND_LIVE_TRADING_CONFIRM=YES_I_UNDERSTAND_REAL_MONEY` |

模拟盘默认最多同时进行 6 笔交易，单笔上限 200 USDT。实盘默认最多 3 笔，单笔上限 20 USDT。
开仓中、持仓中和平仓中的交易均计入上限。若在 `.env.local` 中设置 `PLAYGROUND_MAX_OPEN_TRADES`，该值会覆盖两种模式的默认笔数。
默认杠杆上限为 5 倍。止损幅度必须小于约
`80% × 1 / 杠杆`，确保止损在强平之前触发。其他限制：

- 币安 USDⓈ-M 账户的持仓模式须为双向。旧单向策略仓位继续按原模式管理；
- 同一个合约允许同时管理一个多仓和一个空仓。两侧共用杠杆；
- 同方向已有策略交易、交易所仓位或未成交订单时，拒绝该方向的新单；
- 只能在本地模式（`start-rust-markets.mjs` 启动）下单，和后台监控使用同一个服务器令牌保护。

#### 本次改动的文件

整体链路：页面 → Next.js 转发（带服务器令牌）→ Rust 服务 → 统一执行层 → 币安。

**Rust 后端（`backend/src/`）**

| 文件 | 改动 | 作用 |
| --- | --- | --- |
| `trading.rs` | 新增 | 统一执行与风控。读取账户模式和风控上限。自动开仓时检查风控、设杠杆并挂出场单。每 5 秒核对成交和保护单，使用单独的交易客户端 |
| `store.sql` | 修改 | 新增 `trade` 表，保存每笔交易及其全部订单（JSON） |
| `store.rs` | 修改 | 新增 `save_trade`、`active_trades`、`trade`、`recent_trades` |
| `routes.rs` | 修改 | 交易状态、账号设置和持仓管理接口需要服务器令牌 |
| `main.rs` | 修改 | 启动时创建 `Trader`，打印下单模式，后台运行检查循环 |

**前端（Next.js）**

| 文件 | 改动 | 作用 |
| --- | --- | --- |
| `frontend/app/api/trading/` | 新增 | 本地交易状态和持仓管理请求转发到 Rust 服务 |
| `frontend/lib/trading-request.ts` | 新增 | 交易变更请求的公共检查与转发 |
| `frontend/lib/trading-types.ts` | 新增 | 交易、订单、账户状态的类型定义，以及盈亏估算 |
| `frontend/lib/market-service-proxy.ts` | 修改 | 下单相关路由加入需要令牌的白名单 |
| `frontend/app/markets/use-trading.ts` | 新增 | 每 4 秒读取交易状态，支持账号和持仓管理 |
| `frontend/app/markets/trade-records.tsx` | 新增 | 「下单记录」表格：状态、止损止盈、订单明细、盈亏、市价平仓按钮 |
| `frontend/app/markets/binance-settings.tsx` | 新增 | 在本机账号设置中连接模拟盘或实盘 |
| `frontend/app/markets/market-monitor.tsx` | 修改 | 交易策略区域展示监控设置和下单记录 |
| `frontend/app/markets/markets.module.css` | 修改 | 模拟盘/实盘标签、下拉框、平仓按钮样式 |

**配置与文档**：`.env.example` 增加下单相关环境变量说明；本 README 增加本节。

#### 运行环境

- Node.js 24（项目使用 `URL.parse` 等新接口，Node 20 下下单请求会失败）。用 nvm 时先执行 `nvm use 24`。
- Rust stable。macOS 用 Homebrew 安装 rustup 后，需要把 `/opt/homebrew/opt/rustup/bin` 加入 `PATH`。
- 首次启动会自动编译 Rust 服务，之后启动只需几秒。

#### 配置模拟盘

1. 登录 [demo.binance.com](https://demo.binance.com)，在 API 管理中创建模拟盘 API Key。模拟盘 Key 和实盘 Key 是分开的。
2. 在模拟盘 USDⓈ-M 合约设置里，把「持仓模式」设为 **双向持仓**。
3. 启动（Windows 可直接运行仓库根目录的 `start-trading.cmd`）：

   ```bash
   cd apps/trading
   nvm use 24
   export PATH=/opt/homebrew/opt/rustup/bin:$PATH
   node scripts/start-rust-markets.mjs
   ```

4. 在本机 **交易策略 → 账号设置 → 币安账号** 选择「模拟盘」，填 Key 和 Secret 后点击 **登录**。

#### 测试方法

**第 1 步：离线测试（不需要 API Key）**

在仓库根目录执行：

```bash
(cd apps/trading/backend && cargo test --locked)   # Rust 单元测试
(cd apps/trading/frontend && node --test "lib/*.test.mjs" "app/markets/*.test.mjs" "../scripts/*.test.mjs")
(cd apps/trading/frontend && npx tsc --noEmit -p .)                 # 前端类型检查
```

`trading.rs` 中的测试覆盖：未配置模式或 Key 时不下单；实盘必须设置确认变量，且不能使用模拟盘 Key；
模拟盘客户端的请求地址指向 `demo-fapi.binance.com`；止损幅度超过强平距离、金额超过上限时拒绝下单；
交易记录能正确写入和读出数据库。

**第 2 步：检查连接（只读，不下单）**

浏览器打开 <http://127.0.0.1:3000/markets>，展开 **交易策略 → 账号设置 → 币安账号**：

- 显示「已登录 模拟盘」和可用余额时，可核对账号模式与余额。
- 显示「余额读取失败：API-key format invalid（-2014）」等错误，说明 Key 填错或不是模拟盘 Key。

也可以用命令行查看同一份状态：

```bash
curl -s -H "Host: 127.0.0.1:3000" http://127.0.0.1:3000/api/trading
```

**第 3 步：模拟盘端到端测试**

在模拟盘启用 **异动上涨监控策略** 和 **自动下单**，核对止损、止盈和风控设置，等待符合条件的首报告警。
在 **交易策略 → 下单记录** 中逐项核对：

| 测试项 | 操作 | 页面上应看到 | 币安模拟盘上应看到 |
| --- | --- | --- | --- |
| 开仓 + 挂保护单 | 等待自动开仓 | 状态「持仓中」，开仓成交并挂出场单 | 可查到合约仓位和出场单 |
| 手动平仓 | 点击「市价平仓」 | 状态「已平仓 · 手动平仓」；止损、止盈·已撤销；平仓·已成交 | 仓位和条件单都消失 |
| 止损或止盈触发 | 等待价格达到保护单触发价 | 记录出场原因和成交，撤销剩余条件单 | 仓位消失，出场单清空 |
| 持仓超过 30 分钟 | 保持仓位和出场单，等待超过 30 分钟 | 状态仍为「持仓中」 | 剩余仓位和对应的出场单继续有效 |

触发检查每 5 秒运行一次，页面每 4 秒刷新一次，状态变化最多延迟约 10 秒。

**第 4 步：异常场景（都应拒绝下单，并显示中文原因）**

| 场景 | 预期提示 |
| --- | --- |
| 交易所最小下单金额超过单笔上限 | 最小下单金额超过单笔上限 |
| 同一合约同方向已有进行中的交易 | 已有同方向的策略交易，本次不下单 |
| 币安上已有同方向手动仓位 | 在交易所已有同方向持仓，本次不下单 |
| 账户为单向持仓模式 | 请在币安 USDⓈ-M 合约设置中启用双向持仓 |

**第 5 步：服务重启恢复**

在启动窗口按 `Ctrl+C` 后，单独输入 `y` 或 `Y` 并回车才会停止服务。直接回车、输入其他内容或再次按 `Ctrl+C` 都会取消退出。
停止期间本地仓位管理暂停。重新启动后，检查循环会继续核对成交和保护单。

#### 常见错误

| 错误 | 原因与处理 |
| --- | --- |
| `API-key format invalid（-2014）` | Key 格式不对或填错，检查是否多复制了空格 |
| `Invalid API-key, IP, or permissions（-2015）` | Key 没有合约权限、IP 不在白名单，或把实盘 Key 用在了模拟盘（反之亦然） |
| `Margin is insufficient（-2019）` | 保证金不足，降低金额或提高杠杆 |
| `Rust 行情服务暂时不可用` | Rust 服务没启动或已退出，查看启动终端的报错 |
| 页面显示「仅本地模式可用」 | 没有用 `start-rust-markets.mjs` 启动，或不是通过 `127.0.0.1` / `localhost` 访问 |

#### 切换到实盘前

1. 先在模拟盘完成上面第 3、4 步的全部测试。
2. 实盘 API Key 只开「合约交易」权限，**不要开提现**，并绑定 IP 白名单。
3. 在实盘 USDⓈ-M 账户启用双向持仓。在 Playground 的 **账号设置** 登出旧账户后选「实盘」，
   填实盘 Key 和 Secret，并勾选真实资金下单确认后登录。
4. 实盘单笔上限默认 20 USDT。在启用自动下单前，在「账号设置」核对当前账号模式。

On the docs deployment at `/playground`, press **Run** (or ⌘/Ctrl+Enter) to
execute a snippet. Switch languages with the tabs and load ready-made snippets
from **Examples…**.

## Deploy with Docker (recommended for any shared/public host)

Running user code directly on a host is unsafe (see **Sandboxing & safety**).
The Docker setup makes the **container the trust boundary** — user code can only
touch the container filesystem; the host is unreachable.
Use Docker Compose 2.17 or newer for the named CCXT Rust SDK build context.

```bash
cd apps/trading
PLAYGROUND_AI_URL=http://<host>:<port>/v1/chat/completions docker compose up --build
# → http://localhost:3000
```

The image starts the compiled Rust market service alongside Next.js. It
bundles every runner runtime (Node, Python, PHP, Go, .NET) with CCXT
pre-installed and the Go/C# build caches **warmed at build time**, so first runs
are fast. Pass `--build-arg PLAYGROUND_DISABLED=go` (and/or `csharp`) to keep a
compiled language **install-only** — an escape hatch for a small host where
compiling ccxt-go (~5 GB) would OOM. Pass `--build-arg NEXT_BASE_PATH=/playground`
to serve under a sub-path. `docker-compose.yml` enforces the host protections:

- **minimal bind mounts** → the only host paths mounted are the two append-only
  log dirs (`/var/log/ccxt-playground/{app,proxy}`); nothing else on the host
  filesystem is reachable. (A run shares the app container's fs, so it could write
  to the app log dir — bounded by logrotate below — but cannot escape it; the proxy
  log lives in the separate proxy container, out of a run's reach.)
- **`mem_limit` / `cpus` / `pids_limit` + `--init`** → a user can't exhaust host RAM/CPU, fork-bomb it, or orphan processes;
- **non-root + `no-new-privileges` + `cap_drop: ALL`** → minimal blast radius;
- **egress allowlist** → the app runs on an internet-less `internal` network. All
  outbound goes through the `egress-proxy` (squid) sidecar, which permits the
  exchange API domains generated from CCXT (`proxy/`). Mining pools, C2,
  data-exfil endpoints, and the host's neighbor services are all unreachable —
  even via a raw socket, because the app has no other route out;
- **no inference credential in the container** — the app posts to the endpoint in
  `PLAYGROUND_AI_URL` (deployment-local, reached directly via `NO_PROXY`); that
  endpoint holds the credential, so a run that reads the server's env finds
  nothing worth stealing. Run children also get a scrubbed env;
- **submission logging** → every `/api/run` and `/api/ai` request is logged as
  JSONL (`frontend/lib/log.ts`) for abuse inspection. In production the deploy points
  `PLAYGROUND_LOG_FILE` at a host-mounted file (`/var/log/ccxt-playground/app/`)
  and bind-mounts the squid access log (`/var/log/ccxt-playground/proxy/`), so both
  the submitted code and every outbound exchange request survive container swaps and
  the nightly clean. A logrotate config (`/etc/ccxt-playground/logrotate.conf`,
  hourly cron) hard-caps each at `size 25M × rotate 4` (compressed) so logs can't
  fill the disk; each container's Docker stdout json log is capped via `--log-opt`;
- **daily clean** → the deploy installs a cron that restarts the container nightly
  to wipe any in-container state (runs are already killed at their timeout).

### Egress allowlist — how it stays "exchanges only"
`proxy/generate-allowlist.mjs` instantiates every CCXT exchange and extracts the
hostnames from each `exchange.urls.api`/`urls.test`, producing the squid
`dstdomain` allowlist at proxy-build time. So the permitted set is exactly the
exchange API hosts for the bundled CCXT version (currently ~250 rules). The
production canary smoke test makes real exchange calls *through* the proxy, so a
mis-generated allowlist that blocked exchanges would fail the smoke and abort the
deploy — the egress path is verified on every release.

Code from different users *can* see each other inside the container — that's an
accepted trade-off; the boundary is host-vs-container, not run-vs-run. Note this
also means a run can read the server process's env via `/proc` inside the
container — which is precisely why no inference credential lives there; the
assistant's credential stays behind `PLAYGROUND_AI_URL`.

Verified: from inside the container a run **cannot** read or write host files
(the host `.env.local` doesn't exist there, writes to host paths fail), sees only
the container's `/etc/hosts` and a non-root `/home/playground`, and a crash
(even a hard `SIGILL`) leaves the server healthy.

> **Build on the target architecture.** CCXT's Python wheels crash (`SIGILL`) under
> Docker Desktop on Apple Silicon (arm64) — Python is skipped there and the build
> continues. On a normal **amd64 Linux server** (or native arm64 hardware) all
> runtimes work. To build directly from `apps/trading`, run
> `docker build --platform linux/amd64 --build-context rust_sdk=../../rust .`.

## Production: docs.ccxt.com/playground

Live deploy is automated by [`.github/workflows/deploy-playground.yml`](../../.github/workflows/deploy-playground.yml)
(modeled on the Fumadocs workflow, same box + secrets). On push to `master` under
`apps/trading/**` (or manual dispatch) it: builds the amd64 image on a native
runner → pushes to `ghcr.io/ccxt/ccxt-playground` → SSHes to the docs box →
runs a **canary** on a temp port → smoke-tests (homepage + a real `6*7→42` TypeScript
run) → promotes to the live container only if green (else leaves the old one up).

It's served behind the existing nginx as `location /playground` → the app's
**static IP on the internal network** (`http://172.31.0.10:3000`), alongside the
Fumadocs site at `/`. (Publishing a host port doesn't work on a Docker
`internal` network, but the host can route *into* it — so nginx targets the
container's fixed internal IP, and the container still has no route *out* except
via the egress proxy.)

**All six runnable languages (TypeScript/Python/PHP/Go/C#/Java) run in production.**
The Go warm build (~5 GB peak) happens on the GitHub-hosted build runner, not on
the docs box; the run container's 3 GB cap covers warm `go run`s plus concurrent
Java JVMs (`-Xmx512m` each). On a small box, add `PLAYGROUND_DISABLED=go,java`
to the workflow's build-args to make them install-only again.

One-time box setup (already done on the current box):

- `/root/ccxt-playground.env` (root-only) holding `PLAYGROUND_AI_URL=...`
- the nginx `location /playground` + rate-limited `location /playground/api` block
- GitHub repo secrets reused from the Fumadocs deploy: `DOCS_DEPLOY_SSH_KEY`,
  `DOCS_DEPLOY_KNOWN_HOSTS`, `DOCS_DEPLOY_HOST`, `DOCS_DEPLOY_USER`.

The deploy puts the app on the internal network behind the egress proxy and
installs the nightly-restart cron automatically.

## Runtimes

`npm --prefix frontend run setup-runtimes` provisions isolated, pinned CCXT installs:

- **TypeScript** uses the playground's own `node_modules/ccxt` (run natively by Node — nothing extra).
- **Python** → `runtime/python/.venv` (`pip install ccxt`)
- **PHP** → `runtime/php/vendor` (`composer require ccxt/ccxt`)
- **Go** → `runtime/go` module (`go get github.com/ccxt/ccxt/go/v4`) with its build
  cache **pre-warmed** (cold build of ccxt is ~45s; warm runs ~2s). Needs Go 1.24+.
- **C#** → `runtime/csharp/app` project (`dotnet add package ccxt`) restored and
  build-warmed. Needs the .NET SDK.
- **Java** → `runtime/java/libs` (`io.github.ccxt:ccxt` + transitive jars resolved
  from Maven Central; latest release unless `CCXT_JAVA_VERSION` is pinned) plus a
  precompiled `Playground` proxy helper in `runtime/java/classes`. Needs JDK 21+
  and Maven at provision time (Docker resolves the jars in a throwaway build
  stage, so Maven never ships in the image).

Python and PHP fall back to the surrounding monorepo's CCXT (`../../../python` via
`PYTHONPATH`, `../../../ccxt.php`) if not provisioned. Go, C# and Java show a "run
setup-runtimes" message until provisioned (no fallback — they need the warm
cache/restore/resolved jars to be fast).

## Sandboxing & safety

User code runs in `frontend/lib/runners/sandbox.ts` with:

- **scrubbed env** — the child process only sees `PATH`/`HOME`/`LANG`, never the
  server's secrets;
- **hard timeout** — the whole process group is `SIGKILL`ed after
  `RUN_TIMEOUT_MS` (default 15s);
- **output cap** — combined stdout/stderr is bounded (256 KB);
- **throwaway cwd** — each run gets a temp dir that is deleted afterwards.

Those bound a runaway loop, but they do **not** sandbox the filesystem, memory,
or network: code run directly on the host can read/write any file the server
user can (including secrets), allocate until OOM, and make arbitrary network
calls. So **running `npm --prefix frontend run dev` directly is for local, trusted use only.**

For anything shared or public, use the **Docker deployment above** — the
container is the boundary (no host mounts, mem/cpu/pids limits, non-root). Still
recommended on top:

1. Put `/api/run` behind rate limiting and a per-IP concurrency cap.
2. Restrict the container's outbound network to exchange hosts if you want to be strict.
3. For untrusted multi-tenant use where runs must not see each other, run each
   execution in its own throwaway container (or gVisor) rather than the shared one.

## How Java runs (and how it reaches exchanges)

Java runs server-side like Go/C# (`frontend/lib/runners/java.ts`): each run is compiled
in a throwaway dir (the snippet must be `public class Main`) and launched
against the pre-resolved `runtime/java/libs/*` classpath. Runs go through a
generated `Launcher` that calls `Main.main` and then forces JVM exit —
ccxt-java's pro `close()` leaves Netty's shared event loop alive, so a `watch*`
snippet's JVM would otherwise linger until the hard timeout after `main`
returns.

One wrinkle the other languages don't have: **ccxt-java ignores proxy env
vars** (`System.getenv` never appears in `io/github/ccxt/**`), and its REST
client (`java.net.http.HttpClient`) defaults to *no* proxy. The runner therefore
parses `HTTPS_PROXY`/`HTTP_PROXY` into JVM flags
(`-Dhttps.proxyHost/-Dhttps.proxyPort/-Dhttp.*`), which `HttpClient` honors.
WebSockets are a separate path: ccxt's Netty `WsClient` ignores those flags and
only reads the exchange's own `wssProxy` field, so `watch*` snippets construct
exchanges via `Playground.proxy(new Binance())` — a tiny helper precompiled
into `runtime/java/classes` that sets `httpsProxy` + `wssProxy` from the env
(no-op outside the playground).

## Layout

```
backend/                Rust market service and trading engine
frontend/app/
  page.tsx              playground shell (state lives here)
  api/run/route.ts      POST {language, code} -> execution result
  api/ai/route.ts       POST {messages, language, code} -> streamed completion
frontend/components/             Toolbar, Editor (Monaco), OutputPanel, AssistantPanel
frontend/lib/
  languages.ts          language metadata
  examples.ts           starter snippets per (example, language)
  runners/              sandbox + ts/python/php runners + dispatcher
  ai/assistant.ts       endpoint config + system prompt
scripts/setup-runtimes.sh
```
