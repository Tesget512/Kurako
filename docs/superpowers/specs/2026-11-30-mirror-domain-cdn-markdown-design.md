# Kurako 1.2.3 反代域名轮换、CDN 下载与 Markdown 更新正文设计

- 日期：2026-11-30
- 执行模型：Claude Sonnet 5.5
- 状态：已批准并完成实施
- 关联计划：`to codex/plans/2026-11-30-2301-bgm-lat-update-cdn-markdown-1.2.3.md`

## 目标

本次版本一次性完成以下事项：

1. 将内置 Bangumi 反向代理（Mirrox）首选域名切换为：
   - 站点：`bgm.lat`
   - API：`api.bgm.lat`
   - 图片：`lain.bgm.lat`
   - OAuth 授权页：`https://bgm.lat/oauth`
2. 允许应用在无凭据探测阶段跟随受控 HTTPS 重定向，发现 Mirrox 后续
   更换的域名；通过内容校验后固定新主机，并让 API、封面、OAuth 与收藏
   使用该主机。
3. 应用内更新包优先通过 `ghfast.top`、`gh-proxy.com` CDN 线路下载，
   GitHub 官方附件直链保留为最终兜底。
4. 更新提示正文使用 Markdown 渲染。
5. 版本提升到 `1.2.3+9`。

## 用户已确认的边界

- 当前主域名必须先替换为 `bgm.lat`，不能仅依赖旧域名的重定向。
- 允许应用在用户开启或恢复反向代理时，以无凭据请求跟随受控 HTTPS
  重定向。
- 重定向结果必须通过 TLS 与内容校验后，才能成为凭据接收方。
- 旧 `bangumi.lat` 域名只保留为发现入口，不能直接承载账号令牌、OAuth
  表单或账户 Cookie。

## 当前事实与调研依据

- 2026-11-30 实测 `bgm.lat`、`api.bgm.lat`、`lain.bgm.lat` 均可用；
  API 条目 `541285` 返回有效 JSON，封面地址使用 `lain.bgm.lat`。
- `bangumi.lat` 曾返回 301 到 `bgm.lat`，但短时间重试出现 TLS 失败；
  `lain.bangumi.lat` 仍能 301 到新图片域名，`api.bangumi.lat` 当前
  TLS 失败。旧域名的可用性不一致，不能成为账号链路的直接依赖。
- Mirrox 通过显式路由和单层通配后缀路由发布镜像域名，未配置的 Host
  返回 421。当前部署使用根域、`api` 和 `lain` 三个兄弟主机。
- reqwest 0.13.1 的跨主机重定向会移除 `Authorization`、`Cookie`、
  `Proxy-Authorization` 等敏感头。本设计仍把无凭据发现与凭据验证拆成
  两个独立阶段，不依赖隐式头清理作为唯一保护。
- `ghfast.top` 和 `gh-proxy.com` 对现有 Kurako GitHub Release 附件均
  返回 HTTP 200，`content-length` 与 GitHub 元数据一致。
- `flutter_markdown` 已停止维护；`flutter_markdown_plus` 1.0.12 是延续
  维护版本，支持当前 Flutter 3.47.8 与全部目标平台。

## 非目标

- 不取消 Mirrox 的公共域名约束，也不把应用改成开放式反向代理客户端。
- 不自动接收或安装未知签名、未知大小或非本项目 Release 的安装包。
- 不改变 OAuth 回调地址、令牌格式、收藏同步语义或 Bangumi 官方 API
  协议。
- 不实现从完全无法解析的 DNS 名称中“猜出”新域名。该情况无法只靠 HTTP
  重定向解决。
- 不新增远程域名清单服务；后续如需覆盖主域名 DNS 完全失效，再独立设计
  可信远程清单。
- 不在本任务中创建正式构建、Git 标签、GitHub Release，也不执行
  stage、commit 或 push。

## 架构

### 分层

1. **编译内置默认值**
   - Dart 和 Rust 的首选主机均改为 `bgm.lat` 系列。
   - 旧 `bangumi.lat` 只存在于受限发现别名集合中。
2. **无凭据发现层**
   - Rust 使用独立 HTTP 客户端跟随最多 3 次 HTTPS 重定向。
   - 不附加 Bearer、Anubis Cookie、账户 Cookie 或 OAuth 表单。
   - 负责从站点重定向与新 API 响应中发现站点、API 和图片主机。
3. **内容验证层**
   - API 必须返回条目 `541285` 的有效 JSON。
   - 图片必须从 API 返回的 HTTPS URL 实际下载，响应为 2xx、
     `image/*`、非空且不超过 8 MiB。
   - 未完成两项验证时，反向代理保持关闭。
4. **固定运行层**
   - 验证完成后，Dart 与 Rust 同时固定本次会话的站点、API、图片主机。
   - 所有 Bearer、Anubis Cookie 和 OAuth 表单只发往已固定主机。
5. **失败关闭层**
   - DNS、TLS、重定向次数、主机形态、API JSON 或图片响应任一异常，
     均不启用反代。
   - 不允许“发现失败后把目标加入宽松白名单”的降级路径。

### 数据模型

Rust 暴露给 Dart 的发现结果至少包含：

```text
site_origin    https://bgm.lat
api_origin     https://api.bgm.lat
api_host       api.bgm.lat
image_url      由条目 API 返回且待图片验证的 URL
image_host     image_url 的精确主机
```

运行时还会保存已验证状态：

```text
candidate   发现得到、可供本次验证使用但尚未承载账号凭据的主机
verified    已通过 API 与图片校验、可以承载对应请求的主机
```

Dart 的 `BangumiMirrorHostProof` 校验目标从固定常量改为“当前已验证主机
集合”，但主机仍必须是精确匹配，禁止后缀、通配或 `endsWith` 校验。

## 域名发现算法

### 1. 站点候选

按以下顺序探测：

1. 编译首选站点 `https://bgm.lat/`
2. 仅在首选探测失败时尝试历史发现别名 `https://bangumi.lat/`

每次探测：

- 使用无 Cookie 的独立客户端。
- 最多跟随 3 次重定向。
- 仅允许 HTTPS。
- 拒绝 userinfo、显式端口、IP、单标签主机、`localhost`、`.local`、
  `.internal` 和 `.home.arpa`。
- 记录最终站点 origin。
- 最终响应允许 HTML 或 Anubis 页面；站点只负责发现 origin，不接收
  账号凭据。

### 2. API 候选

按以下顺序尝试：

1. 编译首选 `https://api.bgm.lat/v0/subjects/541285`
2. 由最终站点 origin 派生的站点根域：
   - 若站点主机以 `www.` 开头，去掉 `www.` 后作为根域。
   - 其他情况把最终站点主机直接作为根域。
   - 尝试 `https://api.<根域>/v0/subjects/541285`。
3. 仅在前两项失败时尝试历史发现别名
   `https://api.bangumi.lat/v0/subjects/541285`

每个候选：

- 无 Cookie、无 Bearer。
- 最多跟随 3 次 HTTPS 重定向。
- 若返回有效 `541285` JSON，记录最终 API origin 与主机。
- 若返回可识别的 Anubis 页面，记录该候选供 WebView 验证，但不能据此
  启用反代，也不能接受账号凭据。
- 网络错误、TLS 错误、非预期内容直接尝试下一个候选。

### 3. 图片候选

- API 成功时，取 `images.large/common/medium/small` 中第一个有效 URL。
- 图片 URL 必须为 HTTPS、无 userinfo、无显式端口。
- 用同一个无凭据发现策略请求图片，最多跟随 3 次重定向。
- 最终响应必须是 2xx、`image/*`、非空且不超过 8 MiB。
- 固定最终图片主机，并保存用于后续封面请求的主机级 Anubis Cookie。

### 4. OAuth 站点

- 使用最终站点 origin 加 `/oauth`。
- 授权页由浏览器或系统认证会话打开，允许 Mirrox 的 HTTP 层重定向。
- 令牌交换与续期只在反向代理已启用、站点 origin 已固定且登录开关开启时
  使用该 origin。
- 任何跨主机重定向都不能携带 OAuth 表单或响应令牌。

## 凭据与持久化

### 直接验证

1. 无凭据发现 API 与图片。
2. 两项内容校验通过。
3. 将 direct proof 的主机更新为发现结果。
4. 保存主机与 proof，再打开 Rust 反代开关。

### WebView 验证

1. 发现层返回当前 API 候选与图片候选。
2. WebView 只能访问本次发现的主机集合。
3. 只接受 Anubis Cookie 名称，不接受账户 Cookie。
4. 用 Cookie 和相同 User-Agent 调用 Rust API 探测；成功后再探测图片。
5. 两项成功后保存精确主机与 Cookie proof，再打开反代开关。

### 启动恢复

1. 先执行一次新的无凭据发现。
2. 若保存 proof 的主机与发现主机一致，用保存 Cookie 重新验证。
3. 若主机变化而新 API 与图片可直接验证，替换旧 proof 并继续启用。
4. 若新主机要求 Anubis，则保持反代关闭，提示用户重新验证。
5. proof 解析失败、Cookie 非法或主机不一致时，不迁移 Cookie 到新主机。

### 请求边界

- Bearer 只附加到已验证 API 主机。
- Anubis Cookie 只附加到产生它的精确 API/图片主机。
- 封面下载只接受已验证图片主机或官方封面主机。
- OAuth 页面、令牌交换与收藏请求只在对应功能开关开启时使用 Mirrox。
- 关闭反代时立即清除 Rust 发现的验证状态。

## 用户可见行为

- 首次开启反代仍先尝试无 WebView 的直接验证。
- 域名自动迁移成功时不新增说明性页面，只正常显示“Mirrox 已开启”。
- 新域名要求人机验证时，沿用现有验证页，并显示本次发现的主机。
- 自动发现失败时显示固定文案：
  “无法确认反向代理当前域名，请检查网络或稍后重新验证；不会把账号凭据
  发送给未验证地址。”
- 设置页与详情页的站点、API、图片主机使用当前固定值。
- 发现别名不出现在普通用户文案中，除非用于解释历史兼容或失败排查。

## 更新包 CDN 下载

### 候选顺序

仅对已通过 `isProjectAssetUrl` 校验的官方 GitHub Release 附件 URL 生成：

1. `https://ghfast.top/<官方附件URL>`
2. `https://gh-proxy.com/<官方附件URL>`
3. `<官方附件URL>`

客户端不接受 Release 元数据直接提供任意 CDN 主机。

### 下载规则

- 逐线路尝试，任一完整成功即停止。
- 用户取消时立即停止，不继续尝试后续线路。
- 每条线路返回非 2xx、连接失败、重定向异常、大小不符或内容不完整时，
  可回退下一线路。
- SHA-256 校验失败时清理当前临时文件并尝试下一线路；全部失败才报错。
- 每条线路都校验 `Content-Length`、实际字节数和 Release 元数据大小。
- 重定向只允许当前 CDN 主机、`github.com` 和已知 GitHub 附件存储主机。
- UI 不显示 CDN、线路或镜像标签，只显示正常下载进度与失败文案。
- 下载成功的完整文件仍是唯一会写入最终文件名的文件。

## Markdown 更新正文

- 新增依赖 `flutter_markdown_plus: ^1.0.12`。
- 新增一个可复用 `UpdateNotesMarkdown` Widget，只在更新提示弹窗使用。
- 支持标题、段落、粗体、斜体、删除线、列表、引用、代码、表格和链接。
- 正文可选择复制。
- Release Note 为空时继续显示现有兜底文案。
- 链接只允许 `http`/`https`，使用外部浏览器打开；其他 scheme 不执行。
- 样式使用当前 Material 主题，限制标题尺寸，避免 320 px 宽度溢出。
- Markdown 内容不能执行 HTML、脚本或任意本地文件访问。

## 版本与文档

- `pubspec.yaml`：`1.2.3+9`
- `windows/runner/Runner.rc`：`VERSION_AS_STRING "1.2.3"`、
  `VERSION_AS_NUMBER 1,2,3,9`
- `installer.iss`：`AppVersion "1.2.3"`、
  `VersionInfoVersion=1.2.3.9`
- `CHANGELOG.md` 新增 1.2.3 条目。
- README、关于页、第三方声明和当前反代主题知识更新为 `bgm.lat`。
- 历史版本 CHANGELOG 中的旧域名保留，不改写历史事实。

## 文件边界

预计主要改动：

```text
lib/main.dart
lib/src/services/app_update_download.dart
lib/src/services/bangumi_mirror.dart
lib/src/services/bangumi_mirror_web_host.dart
lib/src/services/bangumi_mirror_web_host_factory.dart
lib/src/services/cover_repository.dart
lib/src/services/flutter_inappwebview_mirror_host.dart
lib/src/services/linux_mirror_web_host.dart
lib/src/pages/bangumi_mirror_verification_page.dart
lib/src/pages/about_page.dart
lib/src/state/update_provider.dart
lib/src/widgets/cover_image.dart
lib/src/widgets/update_banner.dart
lib/src/widgets/update_notes_markdown.dart (new)
lib/src/rust/api/mirror.dart (generated)
rust/src/api/mirror.rs
rust/src/bangumi.rs
rust/src/frb_generated.rs (generated)
rust/examples/zz_mirror_probe.rs
test/app_update_download_test.dart
test/app_update_test.dart
test/bangumi_mirror_test.dart
test/bangumi_mirror_web_host_test.dart
test/cover_repository_test.dart
test/release_version_test.dart (new)
pubspec.yaml
pubspec.lock
windows/runner/Runner.rc
installer.iss
CHANGELOG.md
README.md
THIRD_PARTY_NOTICES.txt
to codex/knowledge/04-auth-mirror-update.md
```

具体文件可在实施计划中进一步拆分，但不得改变上述职责边界。

## 测试设计

### Rust

- 首选域名是 `bgm.lat` 系列。
- 旧域名只在发现别名集合中，不能通过账号凭据校验。
- 无凭据发现客户端不在重定向请求中附加 Cookie/Bearer。
- 超过重定向上限、HTTP、IP、显式端口、userinfo 和异常主机被拒绝。
- API 只接受条目 `541285` 的有效 JSON。
- Anubis 页面只产生待验证候选，不产生已验证状态。
- 图片仅接受 2xx、`image/*`、非空且不超过大小上限。
- 新发现主机验证后 Bearer 只附加到该精确主机。
- 旧 proof 不会把 Cookie 迁到新主机。

### Dart

- 更新弹窗渲染标题、列表、粗体与链接，未显示 Markdown 原文标记。
- 非 HTTP(S) 链接不交给外部打开器。
- 320 px 宽度无溢出。
- CDN 顺序固定为 ghfast、gh-proxy、官方。
- 首条 CDN 失败后成功使用第二条。
- 两条 CDN 均失败后使用官方直链。
- 全部线路失败才报错，取消时不继续回退。
- 每条线路仍执行大小、重定向与 SHA-256 校验。
- 动态站点、API、图片主机精确通过 proof 校验，lookalike 域名拒绝。
- WebView 只允许本次发现主机。
- 封面仓库只允许已验证图片主机。
- 三个版本元数据一致。

### 全量门禁

- `dart format --output=none --set-exit-if-changed`
- `flutter analyze --no-pub`
- `flutter test --no-pub`
- `cargo test --manifest-path rust/Cargo.toml`
- `git diff --check`

## 跨平台影响

- 网络发现、内容校验和 OAuth 路由均位于共享 Dart/Rust 层。
- Android、iOS/iPadOS、macOS、Windows、Linux 使用相同域名策略。
- WebView 平台实现只接收共享层给出的精确允许主机，不新增平台专用发现
  逻辑。
- CDN 下载使用 Dart `HttpClient`，所有平台一致。
- Markdown 是纯 Flutter Widget，不新增原生插件。
- 版本提升影响所有平台打包元数据，但不改变签名、架构或安装策略。

## 验收标准

1. 首选站点、API 和图片分别是 `bgm.lat`、`api.bgm.lat`、
   `lain.bgm.lat`。
2. 旧域名无法直接接收账号或 OAuth 凭据。
3. 模拟站点或 API 重定向到新 HTTPS 主机时，应用可在内容验证后自动
   使用新主机。
4. 任一验证失败时反代保持关闭，且有明确失败提示。
5. 更新包下载实际按两条 CDN、官方兜底顺序执行，最终文件通过大小与
   SHA-256 校验。
6. 更新弹窗正确渲染 Markdown，安全拒绝非 HTTP(S) 链接。
7. 版本为 `1.2.3+9`，Windows 版本资源一致。
8. Flutter、Rust 全量测试和静态检查通过。

## 已知限制

- 如果 `bgm.lat` 也发生 DNS 污染或完全不可解析，而没有任何仍可解析的
  历史发现别名，客户端无法仅靠 HTTP 重定向获知新域名。
- 这种情况下仍需发布包含新默认域名的新版本；可信远程域名清单属于后续
  独立设计。
- CDN 是第三方转发服务，长期可用性不受项目控制，因此必须保留官方直链。
