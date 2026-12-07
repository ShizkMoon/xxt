# xxt 仓库约定

- 本仓库是 xxt（学习通统一客户端）的实现仓库。当前阶段：设计。设计文档落 docs/design/；输入材料 docs/input/ 只读不改。
- 参考实现（Python，已冻结）：C:\Repos\xuexitong-submit。其 xuexitong_submit/ 是写侧参考，xuexitong_mcp/ 是读侧协议参考，tests/ 下有已采集的真实页面可作 fixture。
- 文档与提交信息用中文，提交前缀 docs: / fix: / chore:。引用带 路径:行号 或链接；查不到的结论标「未验证」。
- 设计哲学（约束级）：极简、优雅、全方位超越同类。一切取舍以此裁定；每加一层都要写明删掉它会损失什么。
- 派子代理遵循默认角色约定（scout / researcher / worker / reviewer / oracle）。
