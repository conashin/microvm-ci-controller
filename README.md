# mvos：用完即丟的 Firecracker CI Runner

GitHub Actions / Gitea Actions 的 self-hosted runner。每個 job 一台 MicroVM，跑完丟棄寫入層，從快照還原後等下一個。

```sh
ci-gate/gate.sh          # 靜態檢查 → KVM 測試 → 打包 → 在 Alpine VM 與 LXC 上實裝驗證
ci-gate/gate.sh tier1    # 只跑不需要 KVM 的部分
```

開發機只需要 Docker 與 `/dev/kvm`（完整 gate 需開啟巢狀虛擬化），不需要 root 或本機 Rust。

## GitHub Actions

`.github/workflows/ci.yml`：

- push 和 pull request：只跑 `tier1`（不需要 KVM）。
- 在 Actions 頁面手動執行，或推 `v<版本>` tag：跑完整 CI-Gate 並上傳部署包；tag 另外建立 Release。

完整 CI-Gate 需要 `/dev/kvm`、巢狀虛擬化和約 16 GB 記憶體（安裝測試的 VM 就占 7 GB）。GitHub 公開 repo 的標準 runner 是 16 GB，私有 repo 只有 8 GB；GitHub 也不正式支援巢狀虛擬化，但標準 runner 實測可行。部署包約 1 GB，私有 repo 要留意 artifact 儲存額度。

| 目錄 | 內容 |
|---|---|
| `controller/` | Rust 控制器（musl 靜態執行檔） |
| `guest/` | MicroVM 的 rootfs、PID 1、agent |
| `l1/` | Alpine 宿主的安裝腳本、防火牆、服務 |
| `ci-gate/` | 建置期測試 |
| `deploy/` | 下載、打包、preflight |
| `docs/` | [部署與操作](docs/operations.md)、[設計](docs/design.md)、[可行性報告](docs/feasibility-report.md) |
