# xxt

学习通统一客户端：读（课程、作业、课表、资料、通知、考试安排）、写（作业全题型提交与附件）、刷（异步任务点推进）一体。Rust 实现，CLI 与 TUI 同体二进制，另有调度 daemon。签到不做。

状态：设计定稿，未开工。架构（architecture.md）、Roadmap PRD（roadmap-prd.md）、决策记录（decisions.md）落 docs/design/。

## 设计哲学

极简、优雅、全方位超越现有同类项目。每加一层抽象、一个依赖、一条配置，都要能回答「删掉它会损失什么」；回答不了就删。

## 文档

- docs/input/REDESIGN-v1.md — 编排者草案 v1（生态 15 项目对比、已验证刷课协议、现有三套实现的痛点清单），设计输入，只读
- docs/design/ — 设计定稿三件：architecture.md（架构与取舍）、roadmap-prd.md（M0-M8 里程碑与验收）、decisions.md（D0-D22 决策记录）

## 边界

不做签到（一切形态）；不做 HTTP 自动交卷；不做多租户与代刷。
