# 部署

状态：已实现。`legado serve` 是一个单文件 HTTP 服务，默认只监听
`127.0.0.1:8787`，由 cloudflared / tailscale 或自己的反向代理对外。C ABI 仍是
主接口，HTTP 只服务 Web；Docker、桌面 App、WASM 不是目标。

```
浏览器 / Web ──HTTP+Bearer──> legado serve ──> 引擎（规则 / JS / 网络）
                                   │
                                   ├── sources.json（书源、订阅源、净化规则）
                                   ├── engine/（cookie、变量、缓存）
                                   └── downloads/（下载任务产物）
```

## 构建

HTTP 服务是可选 feature；C ABI 构建不会拉入 hyper / clap。

```sh
cargo build --release --features http --bin legado
# 或
make serve
```

安装到 `~/.local/bin`（可加 `--systemd` 安装用户级 unit）：

```sh
scripts/install.sh
PREFIX=/usr/local sudo -E scripts/install.sh
scripts/install.sh --systemd
```

## 运行

```sh
legado serve --listen 127.0.0.1:8787 --storage ~/.local/share/legado
```

| 选项 | 默认 | 说明 |
| --- | --- | --- |
| `--listen` | `127.0.0.1:8787` | 监听地址；非 loopback 时警告 token 明文传输 |
| `--storage` | `$XDG_DATA_HOME/legado` 等 | token、`sources.json`、cookie、下载目录 |
| `--token` / `LEGADO_TOKEN` | 无 | 显式 token（会出现在进程列表，建议用文件） |
| `--token-file` | `<storage>/http-token` | token 文件 |
| `--no-auth` | 关 | 仅允许 loopback；其他地址拒绝启动 |
| `--max-body-bytes` | 4 MiB | 请求体上限；压缩请求体直接 415 |
| `--max-concurrency` | 8 | 并发引擎调用；满了返回 429 |
| `--max-downloads` | 2 | 并发下载任务 |
| `--max-calls` | 64 | 在途调用上限 |
| `--call-timeout-secs` | 300 | 单个同步调用截止时间 |
| `--download-timeout-secs` | 1800 | 单个下载任务截止时间 |
| `--rate-limit` / `--rate-burst` | 30 / 60 | 每客户端令牌桶；`0` 关闭 |
| `--max-image-mb` | 32 | `/v1/image` 返回图片上限 |
| `--cors-origin` | 无 | 允许的 Origin，可重复；`*` 允许任意 |
| `--allow-private-networks` | 关 | 允许回环 / 私网 / 元数据地址（本地测试用） |
| `--trust-proxy` | 关 | 信任 `CF-Connecting-IP` / `X-Forwarded-For` / `X-Real-IP` |
| `--proxy` / `--direct` | 系统代理 | 交给引擎的代理设置 |
| `--timeout-secs` | 15 | 引擎单个 HTTP 请求超时 |
| `--no-request-log` | 关 | 关闭访问日志 |
| `--log-json` | 关 | 结构化日志 |
| `--log-level` / `RUST_LOG` | `info` | 日志级别 |

### Token

- 首次启动生成 32 字节随机 token，写入 `<storage>/http-token`（`0600`）。
- 之后用 `legado token --storage <dir>` 查看；`--generate` 可在没有时创建。
- 请求带 `Authorization: Bearer <token>`（也接受 `X-Legado-Token`）。
- 只有 `GET` / `HEAD` 接受 `?token=`，方便 `<img>` 和下载链接；这会进入代理日志，
  能用 header 就不要用 query。
- 非 loopback 且没有 token 时拒绝启动；token 比较为常量时间。
- 没有内置 TLS。监听公网地址时 token 明文传输，必须由隧道 / 反代终止 TLS。

### 存储

```
<storage>/
  http-token       # 0600
  sources.json     # 0600，书源 / 订阅源 / 净化规则
  .lock            # 单实例锁（pid）
  engine/          # cookie jar、source.getVariable()、java.cacheFile
  downloads/<job>/<file>
```

目录创建时收紧到 `0700`。`sources.json` 原子写入（临时文件 + fsync + rename），
启动时校验并失败即报错，不静默丢数据。删除 `.lock` 前先确认对应 pid 已退出。

## `/v1`

所有 `/v1` 请求都要 token；`GET /health` 和 `GET /` 不需要。`OPTIONS` 用于 CORS
预检。响应统一带 `x-request-id`、`x-content-type-options: nosniff`、
`cache-control: no-store`（图片和下载文件例外）。

### 通用请求字段

书源 / 订阅源可以三选一：

```json
{"sourceId": "bs_0123456789abcdef"}
{"sourceUrl": "https://example.com"}
{"source": {"bookSourceName": "...", "bookSourceUrl": "..."}}
```

`sourceId` 指向 `POST /v1/sources` 保存的源；`sourceUrl` 按 `bookSourceUrl` /
`sourceUrl` 精确查找。`callId` 可放在正文、`X-Legado-Call-Id` 或 query 的
`call` / `callId`，用于 `DELETE /v1/calls/{id}` 取消；不传则服务生成并通过
`X-Legado-Call-Id` 返回。

任何返回对象都可能额外带：

```json
{
  "warnings": ["..."],
  "logs": ["..."],
  "login": {"values": {}, "refresh": false, "reset": false, "login": false, "exploreRefresh": false},
  "explore": [{"kind": "open", "value": "..."}],
  "requestId": "..."
}
```

`warnings` 是引擎的“继续执行但需要注意”；`logs` 是 `java.log`；`login` / `explore`
是脚本产生的登录 / 发现页意图。

### 端点

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/health` | 无需 token，`{"status":"ok"}` |
| GET | `/v1/version` | 版本 |
| GET | `/v1/capabilities` | 功能、限制、存储计数 |
| GET | `/v1/sources` | 列表，`kind=` / `q=` / `offset=` / `limit=` |
| POST | `/v1/sources` | 注册或更新源，见下 |
| GET | `/v1/sources/{id}` | 完整源（含 header / 登录配置） |
| DELETE | `/v1/sources/{id}` | 删除 |
| POST | `/v1/import` | 分享链接 / URL / base64 / gzip / 裸 JSON |
| POST | `/v1/search` | 搜索 |
| POST | `/v1/explore` | 发现页，可带 `url` / `key` / `page` |
| POST | `/v1/info` | 详情，`bookUrl` |
| POST | `/v1/toc` | 目录，`book` 或 `bookUrl` |
| POST | `/v1/content` | 正文，`book` + `chapter`（也接受 URL） |
| POST | `/v1/cover` | 执行 `coverDecodeJs` |
| POST | `/v1/image` | 用源 header / cookie / 代理取图，返回字节 |
| POST | `/v1/replace` | 替换净化；可传规则或使用已存规则 |
| POST | `/v1/rss/articles` | 订阅文章列表 |
| POST | `/v1/rss/content` | 单篇文章正文 |
| POST | `/v1/download` | 创建下载任务，`202` |
| GET | `/v1/jobs` | 任务列表，`limit=` |
| GET | `/v1/jobs/{id}` | 任务状态 |
| GET | `/v1/jobs/{id}/file` | 下载产物（流式） |
| GET | `/v1/calls` | 在途调用 |
| DELETE | `/v1/calls/{id}` | 按调用取消 |

### 注册源

`POST /v1/sources` 接受：

```json
[{"bookSourceName": "A", "bookSourceUrl": "https://a.test", "searchUrl": "/s?q={{key}}"}]
```

```json
{
  "update": true,
  "bookSources": [],
  "rssSources": [],
  "replaceRules": []
}
```

```json
{"kind": "bookSource", "sources": [{"bookSourceName": "A", "bookSourceUrl": "https://a.test"}]}
```

返回：

```json
{
  "added":   [{"id": "bs_...", "kind": "bookSource", "name": "A", "url": "https://a.test", "enabled": true}],
  "updated": [],
  "rejected": [{"index": 0, "kind": "bookSource", "error": "bookSourceUrl is empty"}],
  "total": 1
}
```

同一 `bookSourceUrl` / `sourceUrl` /（净化规则名 + pattern）会复用 id。默认更新；
`update: false` 时重复项进 `rejected`。全部被拒绝返回 `422`。

### 导入

```sh
curl -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"src":"legado://import/bookSource?src=https://example.com/sources.json","save":true}' \
  http://127.0.0.1:8787/v1/import
```

- `src` 可以是分享链接、URL、base64、gzip 文本或裸 JSON；
- `save` 默认 `true`，导入结果写入 `sources.json`，响应里多一个 `saved`；
- 远程 `src` 先过 SSRF 检查；
- 纯文本 body 也接受（按 `src` 处理）。

### 搜索 / 详情 / 目录 / 正文

```json
{"sourceId":"bs_...","key":"剑来","page":1}
```

```json
{"sourceId":"bs_...","bookUrl":"https://example.com/book/1"}
```

```json
{"sourceId":"bs_...","book":{"bookUrl":"...","tocUrl":"..."}}
```

```json
{"sourceId":"bs_...","book":{"bookUrl":"..."},"chapter":{"url":"...","title":"第一章"}}
```

返回分别是：

```json
{"books":[...],"page":1,"key":"剑来","source":{...}}
{"book":{...},"source":{...}}
{"chapters":[...],"truncated":false,"source":{...}}
{"text":"...","title":null,"images":[],"nextUrl":"","truncated":false,"source":{...}}
```

漫画源（`bookSourceType: 2`）的 `images` 是页面地址；取图用 `/v1/image`。文件源
（类型 3）的 `downloadUrls` 交给 `/v1/download`。

### 替换净化

```json
{
  "text": "正文",
  "target": "content",
  "rules": [{"name":"r","pattern":"foo","replacement":"bar","scopeContent":true,"isEnabled":true,"isRegex":false,"order":1}]
}
```

不传 `rules` 时使用 `sources.json` 里保存的净化规则；可用 `ruleIds` 过滤：

```json
{"text":"...","target":"title","ruleIds":["rr_..."]}
```

返回 `{"text","applied","skipped","errors","ruleCount"}`。

### 下载任务

```json
{"sourceId":"bs_...","url":"https://example.com/book.epub","filename":"book.epub"}
```

`202` 返回任务：

```json
{
  "id": "job...",
  "callId": "call...",
  "status": "queued",
  "statusUrl": "/v1/jobs/job...",
  "fileUrl": "/v1/jobs/job.../file"
}
```

轮询 `GET /v1/jobs/{id}`，成功后：

```json
{
  "id": "...",
  "status": "succeeded",
  "result": {"path":"...","size":1234,"contentType":"application/epub+zip","charset":"utf-8","url":"..."}
}
```

`GET /v1/jobs/{id}/file` 带 token 取文件（支持 `Content-Length`，未实现 Range）。
任务状态保存在内存中；重启后历史任务丢失，已下载文件仍在 `downloads/`。

### 取消

```sh
curl -X DELETE -H "Authorization: Bearer $TOKEN" \
  http://127.0.0.1:8787/v1/calls/cancel-call-01
```

- 只能取消出现在 `GET /v1/calls` 或已在请求头 / 正文指定的 `callId`；
- 同步调用被取消返回 `499` + `{"code":"cancelled","cancelled":true}`；
- 下载任务被取消后，`GET /v1/jobs/{id}` 变为 `cancelled`；
- 取消只影响进行中的调用，不污染下一次。

### 错误

```json
{
  "code": "rule",
  "message": "the toc rule found no chapters",
  "cancelled": false,
  "warnings": [],
  "requestId": "..."
}
```

| HTTP | code | 含义 |
| --- | --- | --- |
| 400 | `bad_request` / `config` / `ssrf_blocked` | 参数错、URL 被 SSRF 拦截 |
| 401 | `unauthorized` | 缺 token / token 错 |
| 403 | `login` | 源需要登录 |
| 404 | `not_found` | 源 / 任务 / 调用不存在 |
| 409 | `conflict` | `callId` 重复等 |
| 413 | `payload_too_large` | 请求体 / 图片超限 |
| 415 | `unsupported_encoding` | 压缩请求体 |
| 422 | `rule` | 规则没命中 |
| 429 | `busy` / `rate_limited` | 并发或速率限制，带 `Retry-After` |
| 499 | `cancelled` | 调用被取消 |
| 501 | `unsupported` / `browser_required` | 引擎不支持（如音频源）；或该源需要宿主浏览器（HTTP 服务没有 WebView 桥） |
| 502 | `network` / `http_status` | 上游网络 / 状态码失败 |
| 504 | `timeout` | 超过 `callTimeoutSeconds` |
| 500 | `internal` | 引擎或存储内部错误 |

## 公网

服务本身只做 HTTP；公网必须由隧道或反代终止 TLS。一步脚本：

```sh
# Cloudflare 临时域名（测试用，域名每次变化）
scripts/public-cloudflared.sh

# Cloudflare 命名隧道（稳定域名）
TUNNEL_TOKEN=... scripts/public-cloudflared.sh

# Tailscale 内网
scripts/public-tailscale.sh

# Tailscale 公网 Funnel
scripts/public-tailscale.sh --funnel
```

脚本会按需启动 `legado serve`、读取 token、打印可复制的 `curl`。`LEGADO_NO_START=1`
使用已有实例；`PORT` / `LEGADO_STORAGE` / `LEGADO_BIN` 可覆盖默认值。

### systemd

`scripts/install.sh --systemd` 写入 `~/.config/systemd/user/legado.service` 并启用。
手工管理：

```sh
systemctl --user daemon-reload
systemctl --user enable --now legado
systemctl --user status legado
journalctl --user -u legado -f
```

unit 只监听 loopback、限制可写路径为 storage、无额外 capability。

### 反向代理

通用 Nginx / Caddy 也可以，只要：

- 只把请求转给 `127.0.0.1:8787`；
- 不缓存 `/v1`（`cache-control: no-store` 已由服务返回）；
- 传 `X-Forwarded-For` / `CF-Connecting-IP` 时，给 `legado serve` 加
  `--trust-proxy`，否则限流按代理 IP 计算；
- 请求体上限至少与 `--max-body-bytes` 一致，超长请求让服务返回 413。

## 安全模型

- **单租户**：拿到 token 就能执行任意书源规则、发网络请求、读写该 storage。
  公开多租户必须另加沙箱，当前不是这个模型。
- **SSRF**：服务对直接传入的 URL（`bookUrl`、`chapter.url`、`image`、`download`、
  RSS、`import src`）做 DNS 解析，拒绝回环 / 私网 / 链路本地 / 元数据 / 保留地址；
  书源 / 订阅源的 base URL 至少做字面量检查。`--allow-private-networks` 关闭检查
  （仅本地测试）。
- **重定向**：引擎跟随上游重定向；服务层无法在每一跳复检。书源规则本身构造的
  请求属于“受信任源内容”，和 C ABI 宿主信任其书源一样。需要更强隔离时，给引擎
  加代理 / 网络命名空间，而不是只依赖 token。
- **请求体**：限制大小，拒绝 `Content-Encoding`（避免请求解压炸弹）；上游响应的
  解压由 reqwest 处理，超时和并发有上限。
- **JS**：单脚本硬上限 120 秒、栈上限 1 MiB；`eval` 不通过 HTTP 暴露。
- **日志**：只记录方法、路径（不含 query）、状态、耗时、peer、request id 和
  call id；不记录 token、请求体、响应体。
- **文件**：storage `0700`，token / sources `0600`，下载路径固定为
  `downloads/<job>/<安全文件名>`，拒绝 `..` 和路径分隔符。
- **TLS**：未内置；公网只用 tunnel 或反代的 HTTPS。不要在公网直接监听
  `0.0.0.0:8787`。

## 已知限制

- 下载任务和在途调用只在内存；重启会丢失任务记录。
- 下载文件接口暂不支持 `Range`。
- 上游重定向不做逐跳 SSRF 复检（见上）。
- 音频源（`bookSourceType: 1`）仍不支持；HTTP 服务没有宿主 WebView 桥，`webView` / 登录 / 挑战页会返回 `browser_required`（501）。
- 引擎自身的已知边界（代理、TLS 校验、规则子集等）见
  [`../README.md`](../README.md) 的「已知边界」。
