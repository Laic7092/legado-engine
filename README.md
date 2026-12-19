# legado-engine

Legado（阅读 3.0）书源规范的 Rust 实现，带 C ABI。

给定书源 JSON 与 URL，引擎发请求、跑规则、执行 JS，返回结果。它不含书架、
阅读界面或数据库——那些属于宿主。

```rust
use legado_engine::model::book_source::BookSource;
use legado_engine::pipeline::{Config, Engine};

let engine = Engine::new(Config::default())?;
let source: BookSource = serde_json::from_str(&json)?;
let books = engine.search(&source, "剑来", 1)?;
let book = engine.info(&source, &books[0].book_url)?;
let toc = engine.toc(&source, &book)?;
let text = engine.content(&source, &book, &toc[0])?;   // 原文，未净化
```

## 部署

C ABI 是主接口；`legado serve` 是可选 feature 的单文件 HTTP 服务，默认
`127.0.0.1:8787`，由 cloudflared / tailscale / 反代终止 TLS。无 Docker、无桌面
App、无 WASM。

```sh
cargo build --release --features http --bin legado
legado serve --listen 127.0.0.1:8787 --storage ~/.local/share/legado
legado token --storage ~/.local/share/legado
```

`scripts/install.sh` 负责构建安装；`scripts/public-cloudflared.sh` /
`scripts/public-tailscale.sh` 一键公网。API、token、限制和安全模型见
[`docs/deployment.md`](docs/deployment.md)。

## 功能

- 规则：CSS、XPath、JSONPath、正则、模板，`&&` / `||` / `%%` 连接，`##` 替换
- JavaScript：`@js:`、`<js>`、`{{…}}`，QuickJS 运行时；`java.*`、`source.*`、
  `book.*`、`chapter.*`、`cookie.*`、`cache.*`、`org.jsoup.*`
- HTTP：每源独立 client、cookie jar、变量存储、代理；超时、重试、
  `concurrentRate` 限速、`Retry-After`
- 取消：任意线程可叫停进行中的调用
- 导入：分享链接、URL、base64、gzip、裸 JSON，可混合书源 / 订阅源 / 净化规则
- 净化：替换净化（`order` / `scope`），`@js:` 规则在沙盒执行
- 订阅源：文章列表、`ruleNextPage` 分页、单篇正文，规则未命中时整页兜底
- 下载：以书源的 header / cookie / 代理原样落盘

## 构建与测试

```sh
cargo build --release --lib    # target/release/liblegado_engine.a
cargo rustc --release --lib -- --print native-static-libs   # 需要的系统库

cargo build --release --features http --bin legado   # HTTP 服务
make serve

make lint       # fmt + clippy（含 http feature）
make test       # 单元测试 + 本地 HTTP 全流程测试
make test-http  # 只跑 HTTP 集成测试
make test-c     # 用 C 程序调用一遍 C ABI
```

## C ABI

声明见 [`legado.h`](legado.h)；接入细节见 [`docs/integration.md`](docs/integration.md)。

| 类别 | 函数 |
| --- | --- |
| 生命周期 | `legado_open`、`legado_close`、`legado_cancel`、`legado_cancel_scope_new`、`legado_version`、`legado_free` |
| 书源 | `legado_search`、`legado_explore`、`legado_explore_page`、`legado_info`、`legado_toc`、`legado_content`、`legado_toc_ex`、`legado_content_ex` |
| 图片 | `legado_cover`、`legado_image`、`legado_free_bytes` |
| 订阅源 | `legado_rss_sources`、`legado_rss_articles`、`legado_rss_content` |
| 导入 / 净化 | `legado_import`、`legado_replace` |
| 下载 / 会话 | `legado_download`、`legado_cookie_header`、`legado_set_cookie`、`legado_cookies`、`legado_clear_cookies` |
| 浏览器桥 | `legado_take_browser_requests`、`legado_webview_result` |
| 调试 / 元数据 | `legado_eval`、`legado_eval_rule`、`legado_sources`、`legado_validate_source`、`legado_take_events`、`legado_last_error`、`legado_last_error_code` |

约定：

- 返回的 `char *` 是 UTF-8，**归调用方所有**：用完 `legado_free()` 释放，`legado_image`
  的字节用 `legado_free_bytes(ptr, len)`。
- 失败返回 `NULL`，原因见 `legado_last_error(engine)`（`legado_open` 失败时传 `NULL`）；
  分类见 `legado_last_error_code()`（`cancelled` / `network` / `rule` …）。
- 被取消的调用返回 `NULL`，`legado_last_error` 恰为 `LEGADO_CANCELLED`。

## 配置

`legado_open(NULL)` 或：

```json
{"storageDir": "/path/to/data", "proxy": null, "timeoutSecs": 15, "userNs": "app", "direct": false}
```

| 键 | 默认 | 说明 |
| --- | --- | --- |
| `storageDir` | 无（仅内存） | cookie jar、`source.getVariable()` 变量、`java.cacheFile` |
| `userNs` | `legado-engine` | 存储文件的命名空间 |
| `proxy` | 系统代理 | `http://` / `https://` |
| `direct` | `false` | 忽略系统代理 |
| `timeoutSecs` | 15 | 单个请求的总超时 |

超时详情：建连上限 10 秒；读超时 60 秒仅对下载有效；`legado_download` 固定
30 分钟总超时，连接停滞 60 秒即判定断开。

## 线程与取消

同一 handle 可多线程并发调用，调用方无需加锁（JS 上下文、当前书源、
请求上下文为 thread-local；cookie / HTTP / JS 存储按 handle 隔离并加锁）。
返回的 `char *` 归调用方所有，用 `legado_free` 释放；错误按调用线程各存一份。
搜索、目录、正文会发 HTTP 并执行 JS，勿放 UI 线程。

`legado_cancel(engine)`（Rust：`engine.cancel()` / `engine.canceller()`）叫停
该 handle 上正在跑的调用；`legado_cancel_scope_new` + `legado_cancel_scope_cancel`
只叫停绑定到该作用域的那一路调用。

- 只影响进行中的调用，之后的调用照常，无需重置。
- 检查点：HTTP 发送、读 body、重试退避、`concurrentRate` 排队、书源脚本、
  下载落盘前。取消不写文件。
- `legado_cancel` 叫停该 handle 上所有进行中的调用；作用域取消只影响自己的调用。
  两者都不污染下一次调用。
- 多个 handle 各自独立的变量、`js_store`、JS 全局、device id 与 HTTP 客户端；
  建议一个 App 一个 handle。

## 已知边界

- HTTP 走 reqwest，不经宿主网络栈。系统代理支持 Windows 注册表、macOS
  `networksetup`、GNOME `gsettings`，其余平台读 `HTTPS_PROXY` 等环境变量。
- TLS 不校验证书与主机名（与 Legado 一致）。
- 浏览器 / 登录：`webView: true`、`java.startBrowser*`、401/403 登录表单和常见
  Cloudflare 挑战会返回错误码 `browser_required`，并把请求描述放进
  `legado_take_browser_requests()`；宿主在 WebView 里完成登录 / 验证后，用
  `legado_webview_result()` 交回最终 URL、HTML 和 cookies，再重试原调用。
  `loginCheckJs` 在状态码判断之前运行，因此 401/403 响应也能被书源改写。
  普通 Cookie 仍可用 `legado_set_cookie` / `legado_webview_result` 导入，
  与 `java.post` 共用同一 per-source jar。
- 下载型书源（`bookSourceType` 3）无章节：`legado_info` 会返回 `sourceType` 与
  `downloadUrls`（每行 `名称::URL`），`legado_toc` 会明确报错，宿主应直接走
  `legado_download`；`charset` 按响应头、BOM、`<meta>`、UTF-8、
  GB18030、Big5 依次嗅探。文本型源（类型 0）可同时带 `downloadUrls`。
- 漫画源（`bookSourceType` 2）按图片处理：`legado_content_ex` 的 `images` 是页面地址
  列表（`legado_content` 返回换行拼接的地址），取图用 `legado_image`（带书源
  header / cookie / 代理，可传 `Referer`）。音频源（类型 1）仍不支持，调用会得到
  `unsupported` 错误码。
- 封面：`legado_cover` 跑 `coverDecodeJs` 得到真实地址；`ruleContent.imageDecode` /
  `imageStyle` 在正文里生效。
- 朗读：`legado_tts_request(engine, tts_json, text, speed)` 把 HTTP 朗读引擎渲染成
  `{url, method, headers, body, charset}`，播放留给宿主。
- `exploreUrl` 分类 JSON 由宿主解析；`exploreScreen`（发现页筛选面板）由
  `legado_sources` 原样返回。翻页用 `legado_explore_page`（填 `{{key}}` / `{{page}}`）；
  `legado_explore` 等价于 `key=""`、`page=1`。`sortUrl` 同理。
- 净化为独立步骤：`legado_content` / `legado_rss_content` 返回原文，宿主用
  `legado_replace` 施加规则；缓存存原文。
- `legado_replace` 的 `pattern` 按 Java 正则处理：Rust 正则走快路径，后向引用 /
  前后向断言退回 QuickJS，`\Q…\E`、`(?x)` 报错并保持原样。被 `scope` 过滤的规则
  进 `skipped`。
- 导入支持 JSON / base64 / gzip，不支持 zip；`src` 指向网页时提示改用 raw 地址。
- 订阅源分页仅走 `ruleNextPage`，`sourceUrl` 中的 `{{page}}` 不自增。
- 净化脚本沙盒只有 `result`，无 `java.*` / `source.*`。
- 书源脚本硬上限 120 秒（兜死循环）。
- 仅在 Linux 上本地验证，其他目标由 CI 构建。
- 已知的语法子集差异：JSONPath 的 `length()` / `min/max/sum/avg` / `=~ 正则` 已补齐，
  其余 Jayway 函数仍未实现；XPath 为 1.0（无 `matches()` 等 2.0 函数）。解析不了的
  规则会进 `warnings`（错误码 `rule`），不再静默返回空。
- 浏览器 / WebView 宿主：引擎走自己的 reqwest，不继承浏览器的代理 / PAC / cookie /
  UA；代理只能在 `legado_open` 配置（HTTP / HTTPS），移动端不检测系统代理，
  运行中不可切换。WebView 的登录态由宿主通过 `legado_webview_result` 显式交回，
  挑战页内容也可作为一次响应回填；部署见 [`docs/deployment.md`](docs/deployment.md)。

## 目录

| 路径 | 内容 |
| --- | --- |
| `src/model/` | 书源、订阅源、书、章节、规则、净化规则 |
| `src/parser/` | 规则引擎、JS 运行时、Java 兼容层、净化 |
| `src/crawler/` | HTTP、cookie jar、URL 规则、限速 |
| `src/cancel.rs` | 取消令牌与作用域 |
| `src/import.rs` | 分享链接 / base64 / URL → 规则数组 |
| `src/pipeline.rs` | 搜索、详情、目录、正文、下载、订阅源、导入 |
| `src/abi.rs` | C ABI |
| `src/http/` | 可选 HTTP 服务：token、源注册表、限流、取消、下载任务 |
| `src/service/` | `browser_required` 请求描述、WebView 结果与 Cookie 结构 |
| `docs/deployment.md` | 部署、HTTP 契约、安全 |
