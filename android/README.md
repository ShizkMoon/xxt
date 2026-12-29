# xxt Android

xxt 的原生 Android 客户端，使用 Kotlin、Jetpack Compose、Material 3 Expressive 与 Navigation 3。它连接自建的 xxt HTTP 服务，负责签到、位置选择、任务派发与验证处理。

## 构建

要求 JDK 17+、Android SDK Platform 37.1 与 Build Tools 37。Gradle Wrapper 固定 Gradle 9.6.0。

```bash
cd android
export ANDROID_HOME=/path/to/android-sdk
./gradlew :app:assembleDebug --console=plain
./gradlew :app:testDebugUnitTest :app:lintDebug :app:assembleRelease --console=plain
```

APK 输出在 `app/build/outputs/apk/`。release 构建产出未签名 APK（`app-release-unsigned.apk`），安装与发布前需配置发布签名。

## 配置服务端

在服务端创建只供手机使用的密钥：

```bash
xxt key create --label phone --scope read,act
```

若密钥绑定了账号，客户端会自动选用可访问的 profile。打开应用后填写服务器地址与密钥；允许 HTTPS 与局域网 HTTP，使用 HTTP 时配对页会显示明文提示。

当前没有二维码配对端点，设备密钥需手工复制。配对、手机接力签到与 blob 上传是服务端下一阶段设计，见 [docs/design/mobile.md](../docs/design/mobile.md)。

## 功能

- 签到：扫描所有进行中的课程签到；支持直接点击签到与已保存位置的位置签到。二维码、手势、签到码、拍照与人脸显示为需要手机接力。
- 地图选点：自绘 OpenStreetMap 瓦片，支持拖动、双指缩放、按钮缩放、设备定位、系统 Geocoder 地址解析与坐标保存。
- 任务：查看服务端任务与等待原因；派发刷课；暂停与继续；长轮询事件；读取待处理验证码图片并提交答案。
- 账户：查看账号列表与服务端登录态；探测登录状态；切换当前账号；切换浅色/深色/跟随系统；Android 12+ 动态取色；退出并更换服务器。

手机端不执行刷课、不保存学习通密码；账号与序列化任务运行在服务端。

## 结构

```
app/src/main/java/com/shizkmoon/xxt/
  MainActivity.kt, XxtApplication.kt, AppContainer.kt
  data/       接口模型、HTTP 客户端、错误映射、加密存储、仓库、瓦片缓存
  location/   设备定位
  util/       地址校验、地图数学、格式化
  ui/         主题、共享组件、配对、签到、任务、账户、路由
app/src/test/java/    JVM 单测
```

- 状态管理：每个页面一个 `ViewModel` 与不可变 `UiState`，UI 只发动作。
- 网络：OkHttp + kotlinx.serialization，统一鉴权与错误信封解析。
- 存储：API 密钥使用 Android Keystore AES-GCM 加密；偏好文件只保存非敏感配置。
- 地图：OpenStreetMap 瓦片，内存与磁盘缓存，遵守署名要求。
- 主题：Material 3 Expressive，统一色板、形状、字体与弹簧动效。

## 权限

- `INTERNET`、`ACCESS_NETWORK_STATE`：连接服务端与读取瓦片。
- `ACCESS_FINE_LOCATION`、`ACCESS_COARSE_LOCATION`：可选，用于地图选点页的“使用当前位置”。拒绝权限不影响手动选点。

明文 HTTP 由 `usesCleartextTraffic=true` 支持，仅用于局域网自建服务。
