# mvos：用完即丟的 Firecracker CI Runner

GitHub Actions / Gitea Actions 的 self-hosted runner。每個 job 一台 MicroVM，跑完丟棄寫入層，從快照還原後等下一個。

```sh
ci-gate/gate.sh          # 靜態檢查 → KVM 測試 → 打包 → 在 Alpine VM 與 LXC 上實裝驗證
ci-gate/gate.sh tier1    # 只跑不需要 KVM 的部分
ci-gate/gate.sh e2e      # 只跑一個步驟；清單見 gate.sh 開頭與 ci.yml
```

開發機只需要 Docker 與 `/dev/kvm`（完整 gate 需開啟巢狀虛擬化），不需要 root 或本機 Rust。

## GitHub Actions

`.github/workflows/ci.yml`：

- push 和 pull request：只跑 `check`，內容同 `tier1`（不需要 KVM）。
- 在 Actions 頁面手動執行，或推 `v<版本>` tag：跑完整 CI-Gate；tag 另外建立 Release。

完整 CI-Gate 拆成多個工作：`check` 與 `build` 同時開始；`build` 打包後，五項測試（`selftest`、`e2e`、`install-lxc`、兩個 `install-vm-*`）各用一台機器平行測同一個部署包。
全部通過後，`bundle` 才以 `mvos-bundle` 為名上傳同一份檔案。`unverified-bundle` 還沒通過測試，不要拿去部署。
某一項失敗時，其他項目照常跑完；按 **Re-run failed jobs** 只重跑失敗的部分。

完整 CI-Gate 需要 `/dev/kvm`、巢狀虛擬化和約 16 GB 記憶體（安裝測試的 VM 就占 7 GB）。GitHub 公開 repo 的標準 runner 是 16 GB，私有 repo 只有 8 GB；GitHub 也不正式支援巢狀虛擬化，但標準 runner 實測可行。部署包約 1 GB，私有 repo 要留意 artifact 儲存額度。

| 目錄 | 內容 |
|---|---|
| `controller/` | Rust 控制器（musl 靜態執行檔） |
| `guest/` | MicroVM 的 rootfs、PID 1、agent |
| `l1/` | Alpine 宿主的安裝腳本、防火牆、服務 |
| `ci-gate/` | 建置期測試 |
| `deploy/` | 下載、打包、preflight |
| `docs/` | [部署與操作](docs/operations.md)、[設計](docs/design.md)、[可行性報告](docs/feasibility-report.md) |
