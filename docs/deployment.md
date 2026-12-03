# 部署

状态：规划。当前只有 C ABI；`legado` HTTP 服务未实现。

C ABI 是主接口；HTTP 只服务 Web。Docker、桌面 App、WASM 均非目标。

## 形态

| 方式 | 用途 |
| --- | --- |
| C ABI | Android / iOS / 桌面宿主嵌入 |
| `legado` HTTP | 单文件，默认 `127.0.0.1:8787`；用户自己的机器或 VPS |
| 公网 | cloudflared / tailscale |

## 运行

```sh
legado serve --listen 127.0.0.1:8787 --storage ~/.local/share/legado
cloudflared tunnel --url http://127.0.0.1:8787
```

- 首次启动生成 token；请求带 `Authorization: Bearer <token>`。
- 非 loopback 且无 token：拒绝启动。
- 无遥测、无官方托管。

## `/v1`

```
GET    /v1/version  /v1/capabilities
POST   /v1/sources  /v1/import  /v1/search  /v1/explore  /v1/info  /v1/toc
       /v1/content  /v1/replace  /v1/rss/articles  /v1/rss/content  /v1/download
GET    /v1/jobs/{id}
DELETE /v1/calls/{id}
```

错误：HTTP 状态 + `{code, message, cancelled, warnings?}`。
取消按调用，不按 handle 全量。

## 安全

- SSRF：拒绝私网、回环、元数据地址；重定向复检。
- 限制 body、解压比、并发、速率。
- JS 限制时间 / 内存 / 栈；`eval` 默认关闭。
- 存储 `0700`；日志脱敏。
- 自托管单租户；公开多租户需独立沙箱。

已知局限见 [`../README.md`](../README.md) 的「已知边界」。
