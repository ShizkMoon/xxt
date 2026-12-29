# 手机端与服务端设计

状态：Android v1 已实现并复用现有 xxt HTTP 命令面；服务端配对与手机接力契约是下一阶段设计，尚未实现。

## 边界

手机是传感器与远程控制面。它读取签到活动、选择并上传位置、向服务端派发刷课任务、查看任务状态、处理图形验证码。学习通协议、会话、刷课、答题与重试都留在服务端。手机不保存学习通密码，也不在本地执行刷课。

参考产品 `aquamarine5/ChaoxingSignFaker`（随地大小签）覆盖多账号签到、指定位置、拍照、二维码、手势、签退、签到码、人脸与自动验证。这里只取功能方向，不复制其实现。

| 能力 | v1 Android | 后续接力 |
|---|---|---|
| 点击签到 | 已实现，直接调用 `checkin.answer` | 无 |
| 位置签到 | 已实现，地图选点后写 `checkin.location` 再签到 | 可增加多地点收藏 |
| 二维码签到 | 界面标记“需要手机接力” | 手机扫码后提交 proof |
| 手势 / 签到码 | 界面标记“需要手机接力” | 手机采集手势或输入码后提交 proof |
| 拍照 / 人脸 | 界面标记“需要手机接力” | 手机采集图片并经 blob 上传后提交 proof |
| 多账号 | 已实现服务端 profile 切换 | 手机端扫码配对新增 profile |
| 刷课与验证码 | 已实现派发、暂停、继续、图形验证码提交 | 推送通知与后台提醒 |
| 自动签退 | 未实现 | 依赖平台事件轮询或推送 |

## v1 复用的服务端能力

Android 直接调用现有 REST 命令面，不另建业务协议。鉴权使用 `Authorization: Bearer <api key>`，账号选择使用 `X-XXT-Profile: <profile_id>`。密钥作用域至少需要 `read` 与 `act`，创建命令为：

```bash
xxt key create --label phone --scope read,act
```

若密钥绑定 profile，客户端可省略账号头。请求失败统一使用 `xxt.error/v1` 错误信封，HTTP 状态映射到 Auth / Forbidden / PhoneOnly / LocationRequired / RateLimited / RiskControl 等错误码。命令契约以仓库 `schema` 输出与 `src/serve/http.rs` 为准。

v1 使用的端点：

| 方法 | 路径 | 用途 |
|---|---|---|
| GET | `/v1/manifest` | 配对时检查必需命令是否存在 |
| POST | `/v1/commands/account.status` | 账号列表、登录态探测 |
| POST | `/v1/commands/course.list` | 读取课程与班号 |
| POST | `/v1/commands/checkin.list` | 读取进行中的签到 |
| POST | `/v1/commands/checkin.answer` | 提交点击或位置签到 |
| POST | `/v1/commands/checkin.location` | 读写已保存签到位置 |
| POST | `/v1/commands/run.status` | 任务列表 |
| POST | `/v1/commands/study.start` | 派发刷课任务，`detach: true` |
| POST | `/v1/commands/study.pause` | 手动暂停任务 |
| POST | `/v1/commands/run.resume` | 继续等待中任务 |
| POST | `/v1/commands/captcha.pending` | 待处理平台验证 |
| POST | `/v1/commands/captcha.answer` | 提交验证答案 |
| GET | `/v1/events?wait=20&after=<cursor>` | 前台长轮询事件 |
| GET | `/v1/blobs/{sha256}` | 下载验证码图片 |

`captcha.pending` 的资产通过 `/v1/blobs/{sha256}` 读取。客户端校验 64 位十六进制摘要，下载后仅在内存中解码显示。

## 服务端设计

### 配对与设备密钥

现状是管理命令 `xxt key create` 手工创建密钥，再在手机端输入地址与密钥。目标流程把它收敛成一次性配对，同时保留手工方式。

建议新增 `phone.pair` 管理命令，只在本机执行，不经 HTTP 暴露：

1. `xxt phone pair --profile <profile> --scope read,act --ttl 5m` 生成一次性配对码，服务端保存哈希、profile、scope、过期时间与使用次数。
2. 输出包含服务器基址与配对码的二维码文本（例如 `xxt://pair?server=...&code=...`），以及短码供手动输入。
3. Android 在配对页扫码或输入短码，向 `POST /v1/phone/pair/exchange` 提交配对码和设备名。
4. 服务端校验一次性码，生成设备 API key，返回密钥与 profile 列表；数据库只存密钥哈希，响应不落日志。
5. 手机把密钥写入 Android Keystore 加密存储。后续请求使用普通 `Authorization: Bearer`。
6. 管理命令 `xxt key list` / `xxt key revoke <id>` 查看与吊销设备密钥；吊销后 `/v1` 立即返回 Auth。

配对码有效期默认 5 分钟，单次使用，按来源 IP 限速。交换接口不要求已有 API key，但必须只接受配对码主体的 TLS 连接；服务端配置要求 HTTPS 时可拒绝明文。此流程尚未实现，实现时需要新增 contract schema、HTTP 路由、store 表与密钥审计。

### 手机接力签到

现有 `checkin.answer` 只接受 `course_id`、`class_id`、`active_id`。二维码、手势、签到码、拍照与人脸目前返回 `PhoneOnly`，因为服务端没有手机采集的信息。

建议保持命令形状，增加可选字段 `proof`：

| 类型 | `proof` 字段 | 手机采集 | 服务端提交 |
|---|---|---|---|
| 二维码 | `{"kind":"qr","payload":"..."}` | 相机扫码得到文本 | 用 payload 构造平台二维码签到请求 |
| 手势 | `{"kind":"gesture","pattern":"..."}` | 手势画板输出顺序编号 | 按平台手势编码提交 |
| 签到码 | `{"kind":"password","code":"..."}` | 输入平台签到码 | 提交签到码 |
| 拍照 | `{"kind":"photo","sha256":"...","mime":"image/jpeg"}` | 相机拍照并上传 blob | 用 blob 走平台上传并签到 |
| 人脸 | `{"kind":"face","sha256":"...","mime":"image/jpeg"}` | 前置相机采集 | 按平台人脸流程提交 |

新的错误码建议为 `ProofRequired`（缺少所需 proof）、`ProofUnsupported`（当前平台活动无法确认采集要求）与 `ProofExpired`（平台活动已结束）。若 proof 类型与平台活动不符，继续返回 `ValidationFailed`。具体编码规则必须由 `src/chaoxing/checkin.rs` 的协议适配确认后再定稿；在未确认前，服务端不把这些类型当成已支持。

拍照与人脸需要短时 blob 上传：

1. 新增 `POST /v1/blobs`，要求 `act` 作用域与 profile，接收原始图片字节或 multipart，必须携带 `Content-Type`。
2. 限制单张大小（默认 5 MiB），只接受 `image/jpeg`、`image/png`、`image/webp`；校验实际图片头，拒绝空字节。
3. 计算 SHA-256 作为 id，写入按 profile 隔离的临时 blob 区，默认 TTL 15 分钟，成功后由签到命令引用，失败或过期清理。
4. 响应返回 `sha256`、`bytes`、`mime`；Android 只上传一次，提交失败不自动重放上传。
5. 现有 `GET /v1/blobs/{sha256}` 只允许读取当前 profile 可访问的 CAS；新增上传 blob 同样按 profile 鉴权，不进入长期 CAS，避免占满 2 GiB 配额。

识别位置放在服务端：二维码文本、手势与签到码由手机原样采集，服务端负责平台协议。拍照与人脸是否需要本地裁剪、压缩由 Android 在采集时完成，服务端只做大小与类型校验。

### 事件、通知与后台

v1 用 `GET /v1/events?wait=20` 在任务页前台长轮询。服务端在事件追加时立即唤醒等待请求，客户端收到事件后刷新任务、验证列表。

后续增加两类消息：

- 服务端 Webhook 事件已经存在，可由运营商或自建推送网关转发到 Android。Android 需要 FCM 凭据时，服务端只存推送 token 与服务端配置，不把 token 写进日志。
- 没有 FCM 时，可选前台服务保持事件长轮询，仅显示常驻通知。是否启用由用户在系统设置决定，Android 14 以上需要声明前台服务类型。

当前版本不启用后台常驻轮询。

### 安全与访问控制

| 面 | 规则 |
|---|---|
| 传输 | 公网部署必须 HTTPS；客户端允许 HTTP 只为局域网自建，并在配对页提示明文风险 |
| 密钥 | 服务端只存哈希，按设备标签吊销；手机只存 Android Keystore 密文 |
| 作用域 | 手机密钥默认 `read,act`；只需查看时创建 `read` 密钥 |
| 账号隔离 | 所有命令按 `X-XXT-Profile` 校验密钥绑定的 profile；跨账号返回 Forbidden |
| 限流 | 配对码交换、blob 上传与签到提交按密钥与 IP 双重限流 |
| 日志 | 请求不记录 Authorization、API 密钥、手机号与签到位置 |
| 位置 | 已保存位置按 profile 存储，命令错误和事件不回显坐标 |
| 验证答案 | 沿用一次性 challenge 生命周期，不落库、不写事件 |

## Android 客户端

### 结构

单 app 模块，按职责分包：

```
android/app/src/main/java/com/shizkmoon/xxt/
  XxtApplication.kt, MainActivity.kt, AppContainer.kt
  data/       DTO、HTTP 客户端、错误映射、加密存储、仓库、瓦片缓存
  location/   设备当前位置读取
  util/       URL 规范化、Web Mercator、时间与字节格式化
  ui/
    theme/    Material 3 Expressive 配色、字体、形状与动效
    components/ 共享组件与 ViewModel 工厂
    pairing/  配对
    checkin/  签到页与地图选点
    tasks/    任务、派发、验证处理与事件轮询
    account/  账号、外观与服务器
    AppShell.kt 主题入口、Navigation 3 与底部导航
```

依赖在 `AppContainer` 手工装配：`AppStore`、`XxtRepository`、`XxtApi`、`TileRepository`、`DeviceLocation`。没有 Hilt、没有 Coil，减少编译期与运行时开销。

### 技术栈

| 组件 | 版本或实现 |
|---|---|
| Kotlin / AGP / Gradle | 2.5.0 / 9.3.1 / 9.6.0 |
| compileSdk / targetSdk / minSdk | 37.1 / 37 / 26 |
| Compose BOM | 2026.12.00 |
| Material 3 | 1.5.0，MaterialExpressiveTheme + MotionScheme.expressive |
| Navigation | Navigation 3 1.2.2，序列化路由与 NavDisplay |
| 网络 | OkHttp 5.5.1，kotlinx.serialization JSON 1.13.0 |
| 图片 | BitmapFactory + LruCache，瓦片另加 32 MiB 磁盘缓存 |
| 存储 | SharedPreferences 只存配置与 Keystore 密文 |

构建启用 R8 与资源压缩，release 开启 `isMinifyEnabled` 与 `isShrinkResources`。

### 界面与状态

每个页面使用单一不可变 UiState、ViewModel 与 StateFlow。页面只发送动作，业务状态由 ViewModel 与仓库维护。

| 页面 | 状态来源 | 主要动作 |
|---|---|---|
| 配对 | 本地输入 + `PairingViewModel` | 验证服务器命令清单、读取账号、探测可用 profile、保存连接 |
| 签到 | `CheckinViewModel` | 并行读取位置、课程与各课程签到活动；提交点击或位置签到 |
| 地图选点 | 本地状态 + `MapPickerScreen` | 拖动/缩放地图、定位、解析地址、保存位置 |
| 任务 | `TasksViewModel` | 刷新任务与验证；派发刷课；暂停/继续；长轮询事件；提交验证答案 |
| 账户 | `AccountViewModel` + `AppStore` | 切换账号、探测登录态、切换主题与动态色、退出配对 |

导航使用 Navigation 3 的 `rememberNavBackStack` 与 `NavDisplay`。底部导航使用 `ShortNavigationBar`，只在签到、任务、账户三个一级页显示；地图页隐藏底部栏，系统返回优先回退页面再回退签到页，最后退出 Activity。

Material 3 Expressive 主题在 `XxtTheme` 中统一提供 `ColorScheme`、`MotionScheme.expressive()`、形状与字体。Android 12 以上可按系统壁纸动态取色；关闭或低版本时使用内置绿色配色。界面不直接写十六进制颜色，间距为 4 dp 的倍数，可点击区域至少 48 dp。

### 网络与错误处理

`XxtApi` 负责拼接服务器前缀与 `/v1/` 路径、添加鉴权头与账号头、解析错误信封，并把 `IOException` 映射为 Transport。`XxtRepository` 按当前连接缓存客户端，连接或账号变化时重建。

错误码到中文提示的映射集中在 `ApiException.kt`。`EventsTruncated` 会清空游标并立即刷新；Auth、Forbidden、ProfileRequired 在长轮询中长退避（30 秒），其他错误退避 5 秒。前台没有任务页时停止长轮询。

配对时会抓取 `/v1/manifest` 并核对必需命令 id。缺少任一命令时拒绝保存连接，避免连到旧服务端后在页面里出现不可解释的失败。

### 地图实现

地图不依赖地图 SDK。瓦片来自 OpenStreetMap 标准瓦片服务，使用 Web Mercator 换算与整数缩放级别 3 至 19。屏幕上的瓦片偏移按设备密度换算，手势拖拽更新中心点，双指缩放按阈值切换缩放级别。

内存缓存保存 48 张瓦片，磁盘缓存放在 `cacheDir/tiles`，上限 32 MiB。用户代理标识为 `xxt-android/0.1 (https://github.com/ShizkMoon/xxt)`，界面固定显示 `© OpenStreetMap contributors`。地址解析使用系统 Geocoder，在 IO 线程执行；解析失败时允许手动输入地址。地址最多 200 字符，与 `checkin.location` 契约一致。

### 存储与隐私

API 密钥使用 Android Keystore 中不可导出的 AES-GCM 密钥加密，密文由随机 IV 与密文拼接后 Base64 存入 SharedPreferences。密钥不写入日志、崩溃信息或导出备份；配置主题与服务器地址才使用明文偏好设置。

退出连接会删除偏好中的服务器地址、密文密钥与选中账号。配对页明文 HTTP 提示只在可信局域网使用。

### 验证

构建与测试命令：

```bash
cd android
export ANDROID_HOME=/path/to/android-sdk
./gradlew :app:compileDebugKotlin :app:testDebugUnitTest :app:lintDebug :app:assembleRelease --console=plain
```

JVM 单测覆盖 URL 规范化、Web Mercator/瓦片/平移、错误码映射与答案输入解析。debug APK 已在 Android 16（API 36）模拟器安装并冷启动，配合本地模拟 HTTP 服务验证了配对页、签到扫描与点击签到、位置保存请求、任务列表与验证弹层、账户页、地图瓦片加载；未出现崩溃。真实 xxt 服务端联调、剩余写路径与仪器测试尚未覆盖，当前没有截图基线。

## 路线

1. 已实现：Android v1 对接现有 30 条命令面中的签到、位置、任务、验证与账号能力；单测与构建门禁通过。
2. 下一阶段：服务端 `phone.pair`、blob 上传与 `checkin.answer` proof 扩展；Android 扫码、手势、签到码、拍照与人脸采集。
3. 之后：推送通知、多地点收藏、自动签退、仪器测试与发布签名流水线。

未实现的能力不会在 Android 界面显示为可用按钮；当前界面把未支持的类型标记为“需要手机接力”。
