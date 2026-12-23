# content-extractor

Harness-independent **content extraction** with per-platform login.

Not a video downloader: a kernel that answers *what content could be extracted
from this input, and by which extractor* — then lets the caller choose. Video is
one content kind among articles, image-text posts, audio, live rooms, game
replays and plain files.

```
cx platforms                          # which sites, and how to log in
cx extractors                         # every content extractor
cx candidates <url>                   # who COULD handle this (plural, ranked)
cx resolve bilibili.article           # the descriptor of a chosen one
cx extract --extractor twitter.tweet https://x.com/user/status/42 -o out
cx extract --extractor twitter.tweet https://x.com/user/status/42 -o out --json
cx login start bilibili qr            # -> {"sessionId":…,"challenge":{…}}
cx login poll <sessionId>             # keep calling until result is done
cx import bilibili ./cookies.txt      # store a finished credential
cx export bilibili > jar.txt          # hand cookies to an extractor
```

## Selection is explicit, never inferred

This is the central design rule. One host serves many content kinds:
`bilibili.com` has videos (`/video/BV…`), column articles (`/read/cv…`), opus
posts (`/opus/…`), audio (`/audio/au…`) and live rooms. A first-match-wins
registry would hand an article to the video extractor and fail as "site
unsupported" — a wrong answer dressed as a missing feature.

So there are two steps and no shortcut:

1. **`candidates(url)`** returns **every** extractor whose patterns suggest it
   could handle the input, ranked by pattern specificity. It is a suggestion
   list. When two extractors genuinely tie (a news.wmpvp.com post may be a video or an
   image-text note, and the URL cannot say which), both are returned with equal
   scores.
2. **`extractor(id)`** resolves the id the caller picked, or refuses with the
   known ids listed. Nothing is guessed.

A host that wants one-shot behaviour shows the candidate list and asks. What it
must not do is pretend the ambiguity was not there.

## Layout

```
crates/
  extractor-core/          kernel: provider contract, registry, cookie codec,
                         account pool, sessions, HTTP — names NO platform
  platform-bilibili/     bilibili: login + 5 content extractors
  platform-youtube/      YouTube: login + 4 extractors
  platform-douyin/       抖音: login + 3 extractors
  platform-tencent/      腾讯视频: QQ ptlogin2 QR + video
  platform-iqiyi/        爱奇艺: QR + video
  platform-youku/        优酷: cookie login + video
  platform-wmpvp/        完美世界电竞 (news.wmpvp.com): video / image-text post
  platform-astralparty/  吉星派对: public match-replay files
  platform-xiaohongshu/  小红书: login methods + note/video descriptors
  platform-twitter/      Twitter/X: login methods + tweet/video descriptors
  platform-generic/      any host: cookie import + file / yt-dlp catch-alls
  extractor-abi/           effects + composition root; the C ABI (libextractor.so)
  extractor-cli/           the `cx` binary
hosts/dsh/               the DeepSeek Harness plugin (JS extractors + UI)
```

Each platform is its own crate, so a site's quirks cannot leak into another's
code and adding a site is adding a crate.

**Naming rule:** a platform is named after its **host**, not an abbreviation —
`platform-wmpvp` for `news.wmpvp.com`, `platform-astralparty` for the game whose
CDN is `feimogames.com`. "Which site is this?" must be answerable from the
directory name alone; `platform-pwp` was not, so it was renamed.

`extractor-core` holds the shared machinery and is handed the platform list by
`extractor-abi` — the kernel itself names none of them.

Two boundary tests enforce this on every build:

* `tests/purity.rs` — the kernel touches no filesystem, environment, process,
  socket, terminal, clock or entropy source. Those arrive as `Storage` and
  `Ambient` arguments.
* `tests/platform_purity.rs` — the same rule for **every** `platform-*` crate,
  discovered by directory scan so a new crate is covered automatically — plus a
  check that no platform names a harness.

## Content kinds and metadata

An extractor advertises `{ id, platform, label, kind, patterns, credentials,
metadataKeys }`. `id` is `<platform>.<name>` and globally unique.

Results carry an **open string→JSON metadata map**. Common keys are conventions,
not schema — `title`, `author`, `id`, `url`, `description`, `duration`,
`thumbnail`, `created_at` — and any extractor adds its own without touching the
kernel, the tools or the UI. An article adds `text`, `images`, `word_count`,
`cvid`; a replay adds `map_name`, `mode`, `round`, `players`.

Every advertised extractor now has a native Rust implementation (`content_extractors()`); there is no advertised-but-missing path left.

| extractor | kind | notes |
|---|---|---|
| `bilibili.video` | video | native yt-dlp wrapper; login raises quality |
| `bilibili.article` | article | `/read/cv…`; parses `__INITIAL_STATE__.detail.modules`, emits Markdown + images |
| `bilibili.opus` | post | `/opus/…`; same renderer, distinct id and metadata |
| `bilibili.audio` / `.live` | audio / live | native yt-dlp wrapper |
| `wmpvp.video` / `wmpvp.note` | video / post | native: one public JSON API; CDN needs a `Referer` |
| `twitter.tweet` / `twitter.video` | post / video | `/status/<id>` is ambiguous, both tie; FxTwitter public JSON + direct `video.twimg.com` MP4, yt-dlp fallback for HLS-only |
| `xiaohongshu.note` / `xiaohongshu.video` | post / video | native: `__INITIAL_STATE__.note.noteDetailMap` for notes, yt-dlp for video; share-link redirects resolve through the host |
| `astralparty.replay` | replay | native protobuf match parser; **the file is the deliverable** |
| `generic.file` | file | native direct-link downloader, content-type decides the extension |
| `generic.ytdlp` | video | native yt-dlp wrapper for the long tail |
| `youtube.*`, `douyin.*`, `tencent.video`, `iqiyi.video`, `youku.video` | video / audio / post / playlist | native yt-dlp wrappers for the existing descriptors |

### Articles are not videos

`bilibili.article` and `bilibili.opus` exist precisely because yt-dlp has no
extractor for them. Both pages embed the same opus front-end state
(`window.__INITIAL_STATE__.detail.modules`), so one walker serves both while the
ids stay separate. The walker renders text, headings, quotes, code fences, lists
and rules, collects every inline and header image, and writes a `.md` artifact
plus the pictures. `params: {"images": false}` skips the downloads.

Three details that matter: the state blob is brace-matched rather than
regex-truncated (it contains semicolons inside strings); 19-digit opus ids are
read from the raw text because `JSON.parse` rounds them; and bilibili serves a
3 KB shell page for most datacentre requests, so the fetch retries with bounded backoff
(through the host's `ExtractContext::sleep`) until the real page arrives instead
of reporting the site as unsupported.

### Game replays

A 吉星派对 replay is a public static protobuf file, not a video:
`sereplaycn.feimogames.com/prod/<16-digit id>` (CN) or `sereplayjp…` (INTL); the
two regions' ids do not overlap. The deliverable is the match file — rendering
needs the game client, which this project does not attempt. Map, mode, rounds
and per-player settlement stats are parsed as convenience metadata.

## Credentials are applied wherever they help

The account pool exists so a logged-in jar gets used — not only where login is
mandatory. Each extractor declares one of three values:

| `credentials` | meaning | cookies sent? |
|---|---|---|
| `required` | extraction fails without a login (members-only, paid) | yes |
| `enhances` | works anonymously, but a login improves it | **yes** |
| `none` | public resource that ignores credentials | no |

`enhances` is the common case and the reason this is three-valued rather than a
boolean: bilibili serves a video at 360p anonymously and 1080p+ with `SESSDATA`;
an article may be fans-only or paywalled; a YouTube video may be age-gated; a
"direct" file link may sit behind auth. A boolean "needs login" collapsed all of
that to `false` and silently dropped the credential the user had set up.

So `bilibili.article`, `bilibili.opus`, `wmpvp.video`, `wmpvp.note`,
`generic.file` and `generic.ytdlp` are all `enhances` and all receive the jar.
Only `astralparty.replay` and the Twitter/X extractors are `none` — public CDNs
and a third-party public API that ignore cookies, where sending a jar would just
leak it to a third party.

Credentials are scoped to the **host**, which is a separate question from which
extractor runs: an article and a video on bilibili share one jar. Native
extractors receive a `Cookie:` header built by `extractor-core::cookies` with
domain/path/secure/expiry filtering, so a cookie for one site never rides along
to another; the legacy JS extractors in `hosts/dsh/lib/content/` use the same rules for DSH fallback. The header is a credential:
it goes into the request and never into a result, metadata, or log.

## Login: platform × method

Orthogonal dimensions, unchanged by the widening:

* **platform** — which site owns the *credentials* (host-scoped, independent of
  content kind).
* **method** — `qr`, `manual`, `sms`, `password`, `browser`. Every platform
  advertises the full enum with `implemented: false` where unsupported, so a
  picker is complete and an unsupported combination returns a structured
  refusal.

Up to 10 accounts per platform; the pinned one is used first and the rest rotate
on rejection.

YouTube deliberately offers no OAuth: a Google bearer token does not authorize
cookie-authenticated requests, so it would report "logged in" while every fetch
stayed anonymous.

## Storage

One root: `$EXTRACTOR_HOME` → `$VLOGIN_HOME` (legacy) →
`$XDG_DATA_HOME/content-extractor` → `~/.local/share/content-extractor`, falling back
to an existing `video-login` directory so an upgrade does not orphan credentials.

```
accounts/<platform>.json     account pool: labels, active pin, metadata
accounts/<platform>.jar.txt  active account's cookies, Netscape format
cookies/<platform>.json      legacy single-account file, read-only, migrated
sessions/<id>.json           in-flight login sessions, mode 0600
```

Sessions are files because the flows are multi-step while the callers are
one-shot CLI invocations and stateless HTTP requests.

## Native extraction protocol

Extraction is split at one boundary:

* `extractor-core::extract` and the `platform-*` content modules are pure
  protocol: an extractor declares what to fetch, parses responses, projects the
  open metadata map and chooses output names. Every effect goes through an
  injected `ExtractContext` (HTTP, download, file write, external tool call,
  deadline, URL-scoped cookie header).
* `extractor-abi` owns those effects for a real machine: bounded HTTP, streaming
  downloads with temp-file cleanup, writes confined to the request `outDir`, and
  external tools with a deadline and process-group kill. Cookie headers are
  attached only when the descriptor says credentials help, and only for matching
  hosts.
* `extractor-cli`, the C ABI and the dsh adapter are thin interfaces over the
  same request/result shape.

`twitter.tweet` and `twitter.video` are the first native Rust implementations;
dsh asks the ABI for an explicit extractor first and falls back to its JS body
only when this build has no native implementation for that id yet.

The `extract` request/response shape is stable:

```json
{
  "op": "extract",
  "extractor": "twitter.video",
  "url": "https://x.com/user/status/42",
  "id": "",
  "options": { "images": false, "format": "bv*+ba/b" },
  "outDir": "/absolute/output/dir",
  "timeoutMs": 600000
}
```

`options` accepts `params` as a legacy alias. The result is
`{ kind, source, files: [{ path, role, bytes? }], metadata, extra }` plus optional
`accountId` / `attempt`. `source` carries `extractor`, `platform`, `url` and
`id`; file paths stay under `outDir`. The CLI prints human-readable text by
default and `{"ok":true,"result":…}` with `--json`.

## C ABI

Two symbols, JSON in, JSON out:

```c
const char *extractor_version(void);
int64_t     extractor_call(const char *request, char *out, uint64_t out_len);
```

The caller owns the output buffer; Rust only writes into it, and there is
deliberately no `extract_free` — the usual alternative requires both allocators
to agree and leaks on every forgetful binding. The return value is the bytes
needed **including** the trailing NUL, or `-1` for a null/non-UTF-8 request. Grow
and retry when it exceeds your buffer. Note the unit is **bytes**, not JS
`String.length`.

Ops: `platforms` (alias `channels`), `extractors`, `candidates`, `resolve`,
`extract`, `route`, `status`, `accounts`, `start`, `browse`, `poll`, `submit`,
`import`, `check`, `pin`, `logout`, `clear`, `cancel`, `export`, `materialize`,
`sweep`.

Every response is `{"ok":true,"result":…}` or
`{"ok":false,"error":{"kind":…,"message":…}}` with `kind` one of `channel`,
`cookie`, `http`, `io`, `json`, `other`. Request fields accept `platform` with
`channel` as a legacy alias.

## Security

* No response ever contains a cookie value. Only `export` / `materialize` return
  secret text, and they exist to feed an extractor's cookie file. Native
  `extract` results and errors never include cookie headers.
* Extraction writes are confined to the request's `outDir`; returned file paths
  are checked against that directory. Extractors with `credentials: none` (the
  Twitter/X extractors) receive no cookie jar at all.
* The one cookie-derived value a host may render is a **count**.
* Errors carry status codes and truncated bodies only.
* Session files are `0600` inside `0700` directories; ids are validated before
  touching the filesystem.
* `browser` extraction drives a Chromium-family browser over loopback DevTools
  rather than decrypting the profile's SQLite — the latter needs three more
  dependencies and breaks when browser and reader are on different machines.

## CCB plugin host

`crates/ccb-plugin` builds `ccb-plugin-content-extractor`, an external ChatChatBridge
(CCB) plugin process speaking the stdio JSON plugin wire protocol v2. It links the
same `extractor-abi::Service` as `cx` and the DSH host.

- flake output: `nix build .#ccb-plugin` (wraps PATH with `yt-dlp` and `ffmpeg`)
- Curated tools: `content:extractors`, `content:candidates` (permission char `r`),
  `content:extract` (permission char `s`, explicit `extractor` required, default
  timeout 300s). The CCB plugin does not accept a caller-chosen `outDir`: every
  extraction writes under the plugin's managed `--out-root` and returned paths
  are verified to stay inside that root. The tool result is the `ExtractResult`
  JSON plus `ccb_send_content`, readable canonical CCB content (card summary +
  `file` segments; falls back to text for very large file lists) that can be
  passed straight to `ccb:send`.
- human command: `/content help | extractors | candidates <url> | extract <extractor> <url-or-id>`.
  Help, extractor list, candidate list, and successful extraction return a
  structured CCB `card` segment (plus canonical file segments for extraction),
  so adapters render image or text according to the target room's card setting
  while extracted files are delivered as attachments directly.
- configured in `~/nix-config` CCB module (`content-extractor.packages.${system}.ccb-plugin`)
  and launched by CCB gateway via `[[plugins]] plugin_id = "content.extractor"`.

Original hosts (`cx`, DSH, C ABI) are unchanged; the output-root restriction and
auto-delivery behavior live only in this CCB plugin crate.

The plugin writes protocol JSON only to stdout; diagnostics go to stderr.

## Build

```sh
nix build            # or: cargo build --release
nix develop          # cargo, rustc, clippy, rustfmt, rust-analyzer, just
cargo test --workspace
cargo clippy --workspace --all-targets   # clean; no warnings
cd hosts/dsh && npm test
```

**Stage new files before `nix build`.** A flake source is the git *index*, not
the working tree: an untracked file is invisible to the build, which then
succeeds while shipping a package missing that file. Verify the output actually
contains what you added — a green build is not proof.

## License

MIT — see [LICENSE](./LICENSE).
