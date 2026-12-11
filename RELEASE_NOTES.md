# OxiDNS Next v0.3.0

## 发布概览

- 完整同步上游 `svenshi/oxidns` 至 `c9daa98d`，包含 OxiDNS v1.7.1。保留 OxiDNS Next 的账户认证、PostgreSQL 和 MySQL 查询记录以及 Redis 缓存。
- 新增 EDNS 选项过滤、分支负载均衡和按应答 IP 筛选与批量删除缓存。同步 DNS 传输、Windows 服务重启、RouterOS 地址列表和 WebUI 分析改进。

## 升级说明

- SQLite 查询记录采用 v2，支持压缩和去重。升级后从空查询历史开始。旧 v1 表保留在磁盘中，新版不会读取或迁移这些表。
- 查询统计接口要求 `since_ms` 和 `until_ms`，常规统计窗口上限为 24 小时。显式使用 `day` 或 `month` 的趋势查询可使用更长的窗口。
- 替换程序前请运行 `oxidns-next check -c <配置文件>`。

## 下载

- 在 Release 附件中选择对应平台的二进制。容器镜像为 `ghcr.io/felixbennettio/oxidns-next:v0.3.0`。
