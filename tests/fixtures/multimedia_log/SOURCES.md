# multimedia/log 采集响应

上报探针的三种形态各一份，命名 `<前缀>__isdrag=<n>__jump=<k>__<状态码>.json`：
前缀是 `mooc-ans` 或 `legacy`，`isdrag` 是上报取值，`jump` 是同一组合里的第几跳，
文件名末尾是 HTTP 状态码，文件内容是服务端原文字节。

## 来源

| 文件 | 来源 |
|---|---|
| `mooc-ans__isdrag=3__jump=1__200.json` | 2026-12-07 真账号实采（objectId `a0b1c2d3e4f5061728394a5b6c7d8e9f`，clazzid 300000012，playingTime 0；路径里的 cpi 与 dtoken 已去掉，不随采集件扩散） |
| `mooc-ans__isdrag=0__jump=1__200.json` | 由上一条复本（未单独采集，见下） |
| `mooc-ans__isdrag=4__jump=1__200.json` | 由上一条复本（未单独采集） |
| `legacy__isdrag=3__jump=1__200.json` | 由上一条复本（未单独采集） |
| `legacy__isdrag=0__jump=1__200.json` | 由上一条复本（未单独采集） |
| `legacy__isdrag=4__jump=1__200.json` | 由上一条复本（未单独采集） |
| `synthetic__isPassed=true__playTime=58__200.json` | **手写，非采集**：`{"isPassed":true,"playTime":58,"duration":2901}` |
| `synthetic__isPassed=1__playTime=2901__200.json` | **手写，非采集**：`{"isPassed":1,"playTime":2901,"duration":2901}` |

为什么是复本：真账号探针总预算 10 跳，前 3 个小时里 7 跳花在定位「缺
`videoFaceCaptureEnc` 参数会 403」上，随后读侧撞 9010 停跑（docs/design/m1-spike.md
§6）。剩下的跳数不够把 6 个组合逐个采集，于是只留一份真实 200 正文，其余复制同一份。

它们的价值是锁住**解析契约**：这份正文不含 `playTime` 与 `duration`，回放正好验证
`parse_report` 在后两键缺失时只回 `isPassed`、不把它当改版。它们**不能**用来判断
isdrag 与路径前缀哪个被服务端接受，那两问至今未验证。

## 两份手写 fixture

`isPassed` 为真的正文当天没有采到（唯一那条 200 是 `false`，见 docs/design/m1-spike.md §5），
而解析层必须同时吃得下真假两态。这两份因此是照 D7 的 0/1 形态手写的，文件名以 `synthetic__`
开头，回放矩阵不会读到它们（回放只按 `<前缀>__isdrag=...` 拼名）。

它们的证据力只到「解析器认这三个键」，不能拿来判断服务端何时回真、回真时带不带 `playTime`。
`crates/xxt-proto/tests/media_report.rs` 用它们锁住了布尔与 0/1 两形态。

## 回放

```bash
xxt brush probe --replay tests/fixtures/multimedia_log/ \
  --variants isdrag=0,3,4 --prefix mooc-ans,legacy --once
```

零网络，出 6 行 JSONL。真值（isdrag、前缀、isPassed 翻转条件）以真跳为准。
