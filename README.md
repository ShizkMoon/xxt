# xxt

学习通协议适配层。把课程、作业、考试、章节任务点这些页面变成稳定的命令与 JSON，交给外部 Agent 处理，再把答案与附件送回平台。Rust 实现，单个二进制，CLI 加 `--json` 就是它的全部接口。

状态：M0、M1、M2 已实施，M3 起待做（作业 Agent 契约与写侧）。进展与验收记录见 docs/design/roadmap-prd.md 与 docs/design/acceptance/。

xxt 不做的事：不内置模型 API，不做语音转写与 OCR，不做 TUI，不调用外部 Agent，不接管任何答题逻辑。它只负责协议、解析、文件物化、答案校验与写入回查。

## 用法

```bash
# 登录与读
xxt login --phone 13800000000 --password-stdin
xxt course list --json
xxt homework list 高数 --json
xxt schedule week --json

# 作业：出题、出文件、交答案（M3）
xxt homework questions 高数 3 --json > question-set.json
xxt homework files 高数 3 --json > asset-manifest.json
xxt homework submit 高数 3 --input answers.json --dry-run --json
xxt homework submit 高数 3 --input answers.json --yes --json

# 考试：同一套形状（M7）
xxt exam questions 高数 1 --json
xxt exam submit 高数 1 --input answers.json --dry-run --json

# study：把章节任务点跑完（视频、音频、文档、阅读、测验），缺答案就停下等补
xxt study start 高数 --json
xxt study status --json
xxt study pending --json
xxt study answer 3394078 --input answers.json --json

# 验证码与临时文件
xxt captcha image --json
xxt captcha answer --input captcha-answer.json --json
xxt temp clean --older-than 7d --json
```

`study` 指完成章节任务点的自动化任务，不表示模型学习。`homework files` 给出的本地文件来自平台侧题目资料（题干图片、选项图片、音频、视频、附件），schema 里仍叫 asset，因为它描述的是题目资产而不是 xxt 的产物。

三条约定：

- `--json` 时 stdout 只有一个 JSON 对象，对应 `schemas/` 下十一份 schema 之一；诊断、进度、警告全在 stderr。
- 输出形状由 `schemas/` 定义，字段只增不改。未知字段、未知版本、相对路径、重复 qid 一律拒收，退出码 2。
- 带答案的写入永远两段式：`--dry-run` 出预览，`--yes` 才上传与提交，提交后回读页面确认结果。

退出码：0 成功、1 传输或内部错误、2 用法与校验失败、3 未登录、4 解析漂移、5 写结果不确定、6 目标歧义、7 部分结果、8 平台挑战（验证码）、9 等外部答案、10 风控退避、130 中断。权威表见 docs/design/architecture.md §11。

临时文件全在系统 Temp 的 `xxt/` 下，asset 按 sha256 内容寻址，CWD 零写入；验证码图片也在那里，命令结束不删，Agent 要读它；`xxt temp clean --older-than 7d --json` 清理过期文件。

## 设计哲学

极简、优雅、全方位超越现有同类项目。每加一层抽象、一个依赖、一条配置，都要能回答「删掉它会损失什么」；回答不了就删。

## 文档

- docs/design/architecture.md：架构正本。Agent 契约、临时文件、asset、上传、study、验证码、退出码、命令面都在这里。
- docs/design/roadmap-prd.md：M0 到 M8 的交付物、验收命令与未验证清单。
- docs/design/decisions.md：D0 到 D67，含废止条目与废止理由。
- docs/design/m1-spike.md：study 协议实测记录。
- docs/input/REDESIGN-v1.md：输入稿，只读。

## 边界

不做签到（一切形态）。不做 HTTP 自动交卷。不做多租户与代刷。不内置答题模型，答案由外部 Agent 给出；平台侧的 AI 实践任务类型只做协议取证，没有证据就不实现。
