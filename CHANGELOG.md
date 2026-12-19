# Changelog

## 0.6.1

### 新增

- 通用 WebView / 登录桥：`webView: true`、`java.startBrowser*`、401/403 登录表单
  和常见 Cloudflare 挑战返回 `browser_required`，请求描述由
  `legado_take_browser_requests()` 取出；宿主用 `legado_webview_result()` 交回
  最终 HTML / URL / cookies 后重试原调用。
- Cookie 会话 ABI：`legado_cookies` / `legado_clear_cookies`；
  `legado_webview_result` 支持带 `domain` / `path` / `secure` / `httpOnly`
  的完整 Cookie 同步。
- `legado_info` 返回 `sourceType`；文件型书源（3）的 `legado_toc` 给出明确提示，
  引导宿主使用 `downloadUrls` + `legado_download`。
- `loginCheckJs` 现在在 HTTP 状态码判断之前运行，401/403 响应也能被书源改写。

### 修复

- `java.startBrowserAwait` 在成功重试后直接返回抓取到的页面，不再重复联网。
- `source.login()` 在有 `loginUrl` 时触发宿主浏览器请求，而不是只留下一个事件。


## 0.6.0

### 新增

- `legado serve`：单文件 HTTP 服务（`--features http`），默认 `127.0.0.1:8787`。
  首次启动生成 `0600` token，所有 `/v1` 请求走 `Authorization: Bearer`；
  loopback 之外没有 token 拒绝启动。
- `/v1`：`version`、`capabilities`、`sources`（注册 / 列表 / 删除）、`import`、
  `search`、`explore`、`info`、`toc`、`content`、`cover`、`image`、`replace`、
  `rss/articles`、`rss/content`、`download`、`jobs`、`calls`。
- 源注册表 `sources.json`（原子写、`0600`、启动校验）；可直接用 `sourceId`
  引用，不必每次传完整书源。
- 按调用取消：`DELETE /v1/calls/{id}`；同步调用返回 `499`，下载任务转为
  `cancelled`。下载是异步任务，支持流式取文件。
- 生产保护：请求体上限、拒绝压缩请求体、并发 / 速率限制、调用与下载截止时间、
  SSRF 检查（含 DNS，`--allow-private-networks` 可关）、storage `0700`、token
  常量时间比较、访问日志不记录 token / body。
- `legado token`、`scripts/install.sh`、`scripts/public-cloudflared.sh`、
  `scripts/public-tailscale.sh`，以及 systemd --user unit。
- HTTP 集成测试：鉴权、源注册、搜索 / 详情 / 目录 / 正文、按调用取消、下载任务、
  请求体上限、SSRF、文件权限。

## 0.5.1

### 修复

- `singleUrl: true` 的订阅源被误当成“整页就是一篇文章”，`ruleArticles` 根本没跑。
  市面上大量订阅源都设了 `singleUrl`，于是文章列表只剩一条整页垃圾。现在 `singleUrl`
  只表示“没有分类列表”，文章列表仍按 `ruleArticles` 解析。
- 订阅源规则未命中时不再报错：`ruleArticles` 命中 0 条 → 返回一篇
  `fallback: true` 的整页文章（`title` 取页面标题，`content` 是可见正文，`link` 是
  页面 URL，`nextUrl` 为空）；`ruleContent` 缺失或求值为空 → 返回整页可见正文。
  `RssArticle` 新增可选 `fallback` 字段（`false` 不序列化，旧宿主可忽略）。
- 发现页列表规则命中 0 条时直接返回空；现在与搜索一致，按详情页解析成单本
  （上游规范 13.4）。
- 搜索 / 发现列表未去重：同一页里重复的书会原样出现。现在按 `LinkedHashSet`
  语义去重保序（上游规范 13.4）。

### 测试

- 用真实书源补齐发现分页的 URL 编译用例：`{{page-1}}`、`(page-1)*20`、
  `page{{page}}`、`<,{{page}}>`，以及 POST body 里的 `page={{page-1}}`。

## 0.5.0

返回值契约变了：所有非 NULL 的 `char *` 现在归调用方所有，用完必须
`legado_free()`（字节用 `legado_free_bytes()`），不再"下一次同线程调用前有效"。
旧宿主不释放只会少量泄漏，不会崩溃。新增函数均为追加。

### 新增

- `legado_free` / `legado_free_bytes`：释放引擎返回的字符串与字节，接受 `NULL`。
  多个返回值可同时持有，失败也不会覆盖上一个结果。
- `legado_cancel_scope_new` / `legado_cancel_scope_cancel` / `legado_cancel_scope_free`：
  按调用取消。作用域绑定在调用线程上，可从任意线程叫停，只影响这一路调用；
  `legado_cancel` 仍叫停全部。
- `legado_cover(engine, source_json, cover_url)`：执行 `coverDecodeJs`，返回真实封面地址；
  脚本出错保留原地址并进 `warnings`。
- `legado_image(engine, source_json, url, referer, &len)`：用书源自己的 header / cookie /
  代理取图，返回原始字节；404、空 body 均为错误，`out_len` 归零。
- `legado_tts_request(engine, tts_json, text, speed)`：HTTP 朗读引擎（模板或 `@js:`）渲染成
  `{url, method, headers, body, charset}`，播放交给宿主。`http_tts_template` 模块此前
  不在编译树里，现在 30 个用例真正参与测试。
- `legado_last_error_code(engine)`：`cancelled` / `timeout` / `network` / `http_status` /
  `rule` / `login` / `config` / `unsupported` / `internal`，成功调用后清空。
- `legado_take_events(engine)`：`java.log`、登录 / 刷新 / 发现页意图、`warnings` 一次取走。
- `legado_toc_ex` / `legado_content_ex`：额外返回 `truncated`、`warnings`、`nextUrl`（截断处
  的续读地址）与 `title`（`ruleContent.title`，此前是死字段）。
- `legado_validate_source(json)`：导入时报告 `supported` / `issues` / `warnings`，例如
  "这是音频源""要 webView""`payAction` 不生效"。
- 漫画源（`bookSourceType` 2）：`content_ex.images` 返回页面地址列表，`imageDecode` 逐张生效。
- `legado_sources` 增加 `exploreScreen`（发现页筛选面板）。
- JSONPath 补齐 `length()` / `size()` / `count()` / `min` / `max` / `sum` / `avg` /
  `first` / `last` 与 `[?(@.k =~ /re/i)]`、`!~` 过滤。

### 修复

- 规则脚本里的顶层 `return`（`@js:return ...`）之前直接报错、结果为空；现在按 Legado 的
  函数体语义执行，多语句 + `return` 也成立。
- `JSONPath` / `XPath` / `CSS` 规则解析失败时静默返回空：现在写进 `warnings`（错误码
  `rule`），XPath 2.0 函数会明确提示"本引擎只支持 1.0"。
- `imageDecode` / `imageStyle` 之前解析后被丢弃，加密图与懒加载图全是坏链；现在会改写
  `<img src|data-src|data-original>` 并注入样式。
- `loginCheckJs` 未执行：登录墙返回的登录页曾被当成正文。现在每次请求后执行，脚本出错
  保留原响应并告警。
- Java 正则（后向引用、lookbehind、占有量词）被 Rust 正则拒绝时静默不替换：现在回退到
  QuickJS 并说明。
- POST / PATCH 失败不再重试（登录、标记已读不会被重复提交）；GET / HEAD / PUT / DELETE 照旧。
- 4xx 错误现在带上响应正文片段（验证码、限流、登录页提示不再被丢掉）。
- 未声明字符集的 GBK / GB18030 / Big5 页面会按 UTF-8 读成乱码；现在依次嗅探。
- `analyze_url` 的错误被拍平成字符串，导致取消 / 超时报成 `internal`；现在保留类型。
- 音频 / 图片源不再返回空章节：音频源报 `unsupported`，漫画源真正取图。
- 下载改为流式写 `.part`，完成才改名；大文件不再整个进内存。
- `legado_last_error` / `legado_last_error_code` 在成功调用后清空。

### 变更

- 多个 handle 的变量、`js_store`、JS 全局、device id、HTTP 客户端互相隔离；同一线程上
  交替使用多个 handle 不再共用 JS 上下文（缓存 4 个上下文，LRU）。
- 超大目录 / 正文不再静默截断：`toc_ex` / `content_ex` 给出 `truncated` 与 `nextUrl`。

## 0.4.1

### 新增

- 导入也认 `yuedu://`：书源仓库的一键导入链接是
  `yuedu://booksource/importonline?src=…`，以前只有 `legado://` 被当成分享
  链接，这种链接会整段被当作正文而报错。`find_scheme_link` 现在同时找两种
  协议头；`importonline` 当作动作而不是类别，`declaredKind` 仍报
  `booksource` / `rsssource`。

## 0.4.0

新增的 ABI 函数均为追加；`legado_explore` 签名未变，老宿主无需改动。

### 新增

- `legado_import(engine, text)`：导入分享链接、URL、`base64:`、data URL、gzip 与
  裸 JSON，也识别夹在文案中的链接。按内容形状分类为书源 / 订阅源 / 净化规则，返回
  原始 JSON 对象（未知字段保留）。`engine` 可为 `NULL`。
- `legado_replace(rules_json, text, context_json, target)`：执行替换净化，按
  `order` / `isEnabled` / `scope` / `excludeScope` / `scopeTitle` / `scopeContent`
  过滤；纯正则走 Rust 正则，后向引用与前后向断言退回 QuickJS。逐条报告
  `applied`（含 `changed`）/ `skipped`（含 `reason`）/ `errors`。
- `legado_rss_sources` / `legado_rss_articles` / `legado_rss_content`：订阅源列表、
  文章列表（`ruleNextPage` 翻页，返回 `nextUrl`）、单篇正文。
- `legado_explore_page(engine, source_json, url, key, page)`：填入 `{{key}}` /
  `{{page}}`，用于发现页翻页。
- `legado_cancel(engine)`：任意线程叫停进行中的调用；被取消的调用错误为
  `LEGADO_CANCELLED`，取消不粘手。Rust 侧为 `engine.cancel()` /
  `engine.canceller()`。
- `legado_version` 的版本号取自 `Cargo.toml`。

### 修复

- 2.x 书源导入后规则为空：规则对象内的旧键名（`ruleSearch.ruleSearchList` 等）
  未被迁移；现在两处都认，嵌套优先。
- 发现页分类无法翻页：请求固定 `page=1`、`key=""`。
- `sources/wenku8.json` 的 `author` / `kind` 缺 `@js:` 前缀，始终为空。
- 净化 `context_json` 传空串时报 JSON 解析错误；现与 `NULL` 等价。
- 净化脚本超时提示显示为"超过 0 秒"。
- 导入指向网页（GitHub blob 等）时只报 serde 行列号；现提示改用 raw 地址。
- 导入带 UTF-8 BOM 的正文解析失败。
- `timeoutSecs` 未生效：总超时为 `max(60, timeoutSecs)`。现按配置值执行，默认 15 秒。
- 下载受单请求超时限制被截断：改为独立的 30 分钟总超时，停滞 60 秒判死。
- `concurrentRate` 仅约束脚本内请求：搜索 / 详情 / 目录 / 正文 / 下载均纳入限速，
  跨线程共享窗口；`java.ajax` 的超时也改用同一默认值。
- `429` / `503` 的 `Retry-After` 被忽略；现按它退避，上限 10 秒。
- 书源脚本无上限，死循环会挂住线程；现由 QuickJS 中断路径在 120 秒终止。

### 内部

- 新增 `src/cancel.rs`、`src/import.rs`、`src/parser/replace.rs`；`src/model/rss.rs`
  补齐解析入口（含 `enable` / `ruleArticleList` 等旧键名迁移）。
- 取消检查点：HTTP 发送、读 body、重试退避、限速排队、书源脚本、下载落盘前。
- CI 增加 `cargo fmt --check`、`cargo clippy -D warnings`、`--test sources` /
  `--test import` / `--test replace` / `--test cancel`。
- 清理 clippy 全部告警与 `cargo fmt` 差异；移除未使用依赖 `serde_with`、`quick-xml`；
  `src/error/error.rs` 合并进 `src/error/mod.rs`。
- `examples/probe` 增加 `import` / `replace` / `rss` 子命令，`explore` 支持页码。

## 0.3.0 及以前

未保留变更记录。0.3.0 含下载型书源（`legado_download`）、`jsLib` 表单登录、
按线程各自的返回值与错误、iOS 真机切片。
