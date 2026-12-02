# 局限与路线图

记录时间：v0.4.1（`4d4a15b`）。行号会随代码变动漂移，只作定位线索。

基线：`cargo test --lib` 197 passed / 0 failed。下面的问题不是回归，而是设计边界
与尚未接线的能力。

## 一、代码里有，但没接线

| 功能 | 证据 | 影响 |
| --- | --- | --- |
| `loginCheckJs` 流程 | 只在 JS 运行时层可 eval（`js.rs` 的 `login_check_js_supports_java_url_and_str_response`），pipeline 没有"响应后执行、用返回的 `StrResponse` 替换 body"的步骤 | 依赖登录取正文的书源为空 |
| `source.login()` / `upLoginData()` / `reLoginView()` | 只写 `LOGIN_EFFECTS`（`js.rs:2824-2838`），`take_login_effects()` 无人调用 | 登录刷新意图被丢弃 |
| explore 意图（`open` / `search` / `openBook`） | `take_explore_intents()` 无人调用（`js.rs:144`） | 发现页联动指令被丢弃 |
| `coverDecodeJs` | `eval_js_cover_decode()` 存在（`js.rs:435`），pipeline / ABI 从未调用 | 封面解密不可达；也没有带源 header / cookie 取图的 API |
| `ruleContent.title` | `rule.title` 在 `rule_engine.rs` 中零引用 | 正文页标题更新拿不到 |
| `imageDecode` / `imageStyle` / `payAction` | 仅存在于 `model/rule.rs` | 图片解密、付费动作未实现 |
| `ruleReview` | `review_rule` 全项目零引用 | 段评 / 书评缺席 |
| `bookSourceType` 1 / 2 | 只在 `abi.rs:261` 汇总，pipeline 不分支 | 音频 / 图片书源不支持（0 文本、3 文件可用） |
| panel / 段评宿主 API | `run_panel_request`、`panel_symmetric_crypto` 等只有测试调用 | 面板能力未暴露给宿主 |
| `http_tts_template.rs` | 不在 `parser/mod.rs`，不参与编译 | TTS 无支持 |
| `service/*` | `await_browser` 等直接返回 "browser login is not implemented" | 浏览器登录、webView cookie 导入未实现 |

## 二、架构性局限

- **多 handle 隔离不完整。**
  `JS_STORAGE_DIR`、`JS_DEFAULT_HTTP` 是进程级 `OnceLock`（`js.rs:57-58`），setter
  用 `let _ = set(...)`：第一个 `legado_open` 赢，后续 handle 的配置被静默忽略。
  `with_http_context()` 全项目无人调用，`ACTIVE_HTTP` 恒为 `None`，`with_source()`
  里的 `source_http_context()` 只能回落到全局默认 client（`js.rs:174-182`、`256`）。
  结果是第二个 handle 的 `java.ajax`、`source.getVariable/setVariable`、登录头都走
  第一个 handle 的 HttpClient / SourceSession。`js_store.json`、`JS_KV`、
  `JS_LIB_CACHE` 同样全局，且不按 `user_ns` 分区。
- **阻塞 ABI + 线程本地结果。** 返回指针只在下一次同线程调用前有效，宿主必须立刻
  拷贝；无法一次调用拿多个结果，也没有显式 free / owned 缓冲区。
- **取消是 handle 级一刀切。** 不能只取消某一个并发任务；同 handle 多任务一起死。
- **下载整文件进内存。** `fetcher.rs:293` 先 `res.bytes()` 全量读，再
  `write_atomically`；大 TXT 会吃满内存，没有进度、断点续传。
- **错误只是字符串。** 无错误码；成功调用后 `legado_last_error` 不清空旧错误；
  宿主难以区分网络失败 / 规则为空 / 登录失效 / 取消。
- **进程级内存缓存。** `JS_KV` 上限 2048 条，`js_store` 文件无上限，JS 上下文按
  线程常驻，长期运行内存只增不减。
- **TLS 不校验**（与 Legado 一致），但没有 opt-in 开关、自定义 CA、证书固定。

## 三、语义差距与静默失败

- **规则 `##` 正则只走 Rust regex。** `apply_regex_replace` 在 `Regex::new` 失败时
  原样返回（`util/text.rs:7-13`、`rule_engine.rs:3379`）：后向引用 / lookbehind
  静默不生效。只有独立的 `legado_replace` 会退回 QuickJS，两条路径不一致。
- **XPath / CSS / JSONPath 都是子集。** scraper + jsoup 伪类（`html.rs:367`，没有
  `:has`）；`jsonpath_lib 0.3` 不支持部分过滤 / 函数；XPath 1.0 无扩展。
- **HTTP 状态 >= 400 直接报错**（`pipeline.rs:119`），拿不到错误页 body。
- **POST 也会重试**，登录 / 写操作可能重复提交。
- **分页硬上限且静默截断**：目录 40 页、正文 10 段、RSS 10 页
  （`pipeline.rs:202/248/346`），不告诉宿主"被截断"。
- **导入无 zip、无去重 / 合并 / 更新**；远程导入必须带 engine
  （`legado_import` 在 `engine == NULL` 时只走 `import_text`）。
- **字符集嗅探回退只有 GB18030**，Big5 / Shift-JIS 等靠响应头。

## 四、性能

- **规则编译每次重做。** `regex::Regex::new` 在 `regex_extract_first` /
  `eval_field_*` 每字段每元素调用一次（`rule_engine.rs:2255` 等）；XPath
  `Factory::new().build()` 也是每字段每元素（`2859`、`2879`）；JSONPath 每次
  `jsonpath_lib::select` 重新编译。`TOC_PARALLEL_MIN_ITEMS = 120` 的并行阈值
  本身就是性能妥协。
- 每个 `Engine::new` 建一个 2-worker tokio runtime，再加全局 JS runtime（2 worker）；
  多 handle 线程数线性增长。

## 五、测试与可观测性

- 只在 Linux 本地跑全流程；CI 只**构建** macOS / Windows / iOS / Android，不运行测试。
- 没有 fuzz / 属性测试覆盖规则解析器和 JS 桥；没有与 Kotlin Legado 的录制 fixture
  兼容性对照。
- `take_js_logs()` 从未暴露给宿主；`tracing` 只有零星 `warn!`，没有 log 回调、
  metrics、规则求值调试输出。

## 六、浏览器 / WebView 宿主与代理

> 部署见 [`deployment.md`](deployment.md)：C ABI 主接口，Web 用 HTTP，WASM 非目标。

按「宿主是浏览器」的三种形态看：

- **WASM 直接在页面里跑：跑不起来。** `tokio` 多线程、reqwest 的 socket /
  rustls、`rquickjs` 的原生编译、`.a` 静态库加载都不成立。需要单独 target +
  单线程 runtime + 基于 `fetch` 的传输层，JS 引擎也得换成宿主自带或把 QuickJS
  编到 wasm，不是改个配置能解决的。
- **WebView / Electron 等宿主：网络不经过浏览器。** 引擎以 C ABI 嵌入宿主，
  走自己的 reqwest，**不继承浏览器的代理 / PAC / cookie / UA / CORS**。浏览器里
  配好的代理对它无效；反过来浏览器登录拿到的 cookie 也不在引擎的 cookie jar 里
  （`service/webview_cookies.rs` 只有结构体，`SourceCookieJar::snapshot()` 没接线）。
- **浏览器前端 + 服务器侧引擎：代理只能配在服务器进程。** 浏览器无法按用户 /
  请求把代理传下来。

代理本身的能力边界：

- 只能在 `legado_open` 配置一次：`proxy` 仅接受 `http://` / `https://`
  （`resolve_manual_proxy`），`direct` 忽略系统代理；handle 生命周期内不可改。
- 系统代理只检测 Windows / macOS / Linux（`platform_system_proxy`）；Android / iOS
  返回 `None`，只能等 `HTTPS_PROXY` 等环境变量或显式传 `proxy`。
- 不支持 SOCKS5（reqwest 未开 `socks` feature）、PAC、可配置 `no_proxy`；
  `NoProxy` 固定为 `localhost,127.0.0.1,::1`。
- `HttpClient::configure_proxy()`（运行时切换并清 source client 缓存）已经实现，
  但**没有任何 ABI 暴露**，是死代码。
- `direct` 只作用于 pipeline 的 `Engine::context`；JS 侧 `source_http_context` 仍走
  `source_context`，`direct: true` 时 `java.ajax` 可能仍然走代理。
- 没有代理池 / 按请求回调；换代理要重建 handle。有 `storageDir` 时 cookie / 变量
  可从磁盘恢复，纯内存模式会丢；也没有「只换代理、不换会话」的入口。

## 七、路线图

### P0 正确性与隔离

- [ ] 把 JS 侧状态收进 Engine：去掉 `JS_STORAGE_DIR` / `JS_DEFAULT_HTTP` 的
      `OnceLock`，让 `with_source()` 显式接收本 engine 的 `SourceHttpContext`；
      `js_store` / `JS_KV` / jsLib cache 按 `user_ns + storageDir` 分区，加多 engine
      集成测试。
- [ ] 接通事件通道：`legado_open` 可选回调（日志、`login`、`refreshExplore`、
      explore intent），或 `legado_take_events(engine)` 返回 JSON。
- [ ] 实现 `loginCheckJs` 主流程：响应后执行、用返回的 `StrResponse` 替换 body、
      按 `LoginEffects` 跑 `loginUrl`。
- [ ] 规则 `##` 复用 Java 正则兼容层：Rust regex 失败时退回 QuickJS；失败进
      warnings，不静默返回原文。
- [ ] 流式下载：`bytes_stream()` 边读边写 `.part`，支持进度、取消、断点；保持
      `legado_download` 签名，新增 `legado_download_ex`。
- [ ] 代理运行时配置：把 `HttpClient::configure_proxy()` 接成
      `legado_set_proxy` / `legado_proxy_status`，支持 system / manual / direct；
      `legado_open` 增加 `noProxy`；修正 `direct` 在 JS 侧不生效的问题。
- [ ] 冻结与传输无关的 JSON 契约（`/v1`），HTTP / C ABI 共用；先按
      `deployment.md` 落接口，再写实现。
- [ ] `legado` 单文件最小可用：axum + 有界 blocking 池 + 每用户 handle +
      per-call cancel + 流式下载；默认 `--listen 127.0.0.1`，不提供 Docker。

### P1 ABI 与能力补齐

- [ ] 结构化结果 / 错误：`legado_content_ex` 返回 `{text, title, nextUrl, warnings}`，
      `legado_toc_ex` 返回 `{chapters, truncated}`；错误码枚举；显式释放或
      caller-owned 缓冲；分页上限变成配置项。
- [ ] 图片 / 封面 API：带源 header / cookie 取图、应用 `coverDecodeJs`、图片缓存；
      正文 `imageDecode`。
- [ ] 按调用取消：`legado_cancel_call(engine, call_id)`，兼容现有 `legado_cancel`。
- [ ] 服务端安全基线：SSRF（DNS 解析后拒绝私网、重定向复检）、响应与解压大小
      上限、JS 内存 / 栈上限、每用户配额；细节见 `deployment.md`。
- [ ] 单文件分发：Linux x64 / arm64 / armv7、macOS x64 / arm64、Windows x64 的
      release 压缩包 + `SHA256SUMS`；安装脚本、Homebrew / Scoop / AUR 配方；
      本机 / 服务器部署示例见 `deployment.md`。
- [ ] 移动端系统代理：Android `ProxySelector` / `ConnectivityManager`、iOS
      `CFNetworkCopySystemProxySettings`，或在 `legado_open` 强制宿主显式传入；
      补 SOCKS5（reqwest `socks` feature）与可配置 `noProxy`；PAC 由宿主注入。
- [ ] 导入增强：zip、按 URL 去重 / 合并、2.x 迁移校验；离线导入支持注入 HTTP。
- [ ] 按目标补功能：音频 / 图片书源（type 1 / 2）、`ruleReview`、panel、TTS。
- [ ] `legado_last_error` 成功时清空。

### P2 性能、生态与安全

- [ ] 规则编译缓存：CSS / XPath / JSONPath / 正则预编译并按 `(source_url, rule)`
      复用，先 benchmark 再改。
- [ ] 缓存层：章节正文 / 图片 / jsLib + ETag，复用 `CacheManifest`；cookie / 变量
      静态加密（目前明文 JSON）。
- [ ] 可观测：`tracing` subscriber 回调、metrics（请求数 / 缓存命中 / 耗时）、规则
      求值 dump、`legado_validate_source` 预检未实现特性。
- [ ] 质量：录制真实站点 fixture + 与 Kotlin Legado 输出 diff；`cargo-fuzz` 规则
      解析器与 JS 桥；跨平台 CI 跑测试；JS 内存上限。
- [ ] 接入体验：UniFFI / cbindgen 生成 Swift / Kotlin / Python 绑定；async 包装；
      ABI 版本号与兼容策略。
- [ ] 浏览器形态：WASM 探针仅在“纯浏览器、零安装”需求明确时启动；WebView 宿主
      优先 HTTP 服务，其次接通 cookie / 代理桥（`webview_cookies` + `service` 桩）。

## 八、优先三件事

1. Engine 级隔离（P0-1）。
2. `loginCheckJs` + 事件回调（P0-2/3）。
3. 流式下载 + 结构化错误（P0-5 / P1-1）。

Web：加 `/v1` 契约 + `legado` HTTP 服务；代理运行时配置仍为 P0。
