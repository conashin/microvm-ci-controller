# 部署與操作

## 1. 前置（Proxmox VE）

宿主可以是 VM 或特權 LXC 容器，之後的步驟相同。**建議用 VM**：

| | VM（建議） | 特權 LXC |
|---|---|---|
| 隔離 | 逃出 MicroVM 的工作還隔著一台 VM | MicroVM 直接跑在 PVE 的 kernel 上；容器內的 root 形同 PVE 的 root |
| 虛擬化層數 | 兩層 | 一層，較快 |
| kernel | Alpine 自己的 | PVE 的；PVE 更新 kernel 後會自動重新 bake |

### 用 VM

1. 把部署包裡的 `preflight-pve.sh` 放到 PVE 上執行：`./preflight-pve.sh <VMID>`。
2. 建一台 Alpine 3.24 或 3.25 VM：CPU type `host`、關閉 balloon。
   兩版的安裝測試都通過；但 3.25 的 kernel 7.3 不在 Firecracker 測試過的清單內（3.24 是 6.18），求穩選 3.24。
   磁碟開啟 discard。RAM 要大於 `memory_budget_mib` 加上約 4 GB。
3. 建議再用 PVE 防火牆限制這台 VM 的對外連線（第二道防線）。

### 用特權 LXC

在 PVE 上以 `root@pam` 執行。ID、storage、bridge、容量換成您的；`--memory` 要大於 `memory_budget_mib` 加上約 4 GB。

```sh
pveam update && pveam available --section system | grep alpine-3.24
pveam download local alpine-3.24-default_20261105_amd64.tar.xz
pct create 101 local:vztmpl/alpine-3.24-default_20261105_amd64.tar.xz --hostname mvos \
  --ostype alpine --unprivileged 0 --features nesting=1 --dev0 /dev/kvm --dev1 /dev/net/tun \
  --cores 16 --memory 40960 --swap 0 --rootfs local-zfs:200 --net0 name=eth0,bridge=vmbr0,ip=dhcp --onboot 1
```

再把這兩行加到 `/etc/pve/lxc/101.conf`（有快照時要放在第一個 `[` 之前）：

```
lxc.cap.drop:
lxc.cap.drop: mac_admin mac_override sys_module sys_rawio sys_time
```

第一行清空 Alpine 容器預設收走的權限（jailer 需要其中的 `mknod`），第二行把真正危險的收回去。然後：

```sh
./preflight-pve.sh 101
pct start 101
pct push 101 mvos-0.1.9.tar.gz /root/mvos-0.1.9.tar.gz
pct enter 101                     # 接著照第 2 節安裝
```

- `nesting=1` 是 jailer 切換 root（`pivot_root`）與建立網路 namespace 所需；AppArmor 仍然開著，不要改成 `unconfined`。
- PVE 的 `kvm_intel nested` 若開著，job 有機會在 PVE 的 kernel 上再開 VM。這台 PVE 沒有其他 VM 需要巢狀虛擬化時，建議關掉。
- 範本沒有 SSH 伺服器；`ADMIN_CIDR` 仍要填，之後裝了才用得到。

## 2. 安裝（L1 VM 或容器）

```sh
tar -xzf mvos-0.1.9.tar.gz && cd mvos-0.1.9
./preflight-l1.sh                 # 以 root 執行（提示字元為 #）；有 FAIL 就先處理
ADMIN_CIDR=192.168.1.0/24 ./l1/install.sh
```

`ADMIN_CIDR` 是防火牆啟用後仍可 SSH 進來的網段，設錯會把自己鎖在外面（改從 PVE console 修 `/etc/mvos/nft-vars.nft`）。

```sh
mvos-controller selftest
```

`selftest` 在這台機器上做一次快照，再連續還原 5 次，檢查寫入層已丟棄、時鐘已校正。
**失敗時**在 `/etc/mvos/mvos.toml` 的 `[global]` 加 `restore = "cold"` 再跑一次：行為相同，每個 runner 慢約 1 秒。

## 3. 設定 Repo

編輯 `/etc/mvos/mvos.toml`（範例內有註解）。token 檔權限 600。

- **GitHub**：fine-grained token，僅選需要的 Repo，權限 `Administration: Read and write`、`Actions: Read`。
- **Gitea**：有該 Repo 管理權限的 access token。Gitea 在內網時，另外在 `/etc/mvos/nft.d/` 放行（見該目錄的 README）。

```sh
mvos-controller check-config
rc-update add mvos-controller default
rc-service mvos-controller start
mvos-controller status            # 詳細記錄在 /var/log/mvos/controller.log
```

改設定後 `rc-service mvos-controller restart`。重啟會中斷執行中的 job。

Builder 會把用完的閒置記憶體還給 L1（guest 的 page cache 除外；閒置超過 `idle_timeout_minutes` 關機才全部釋放）。
若 builder 開機或 build 出現異常，可在 `[builder]` 設 `free_page_reporting = false` 關閉。

### 映像快取（pull-through mirror）

`[global] registry_mirror` 決定 job（`docker pull`、`container:`）與 Builder（`buildctl` 的 `FROM`）先去哪拉 **Docker Hub** 映像：

| 值 | 行為 |
|---|---|
| `"off"`（未設定時） | 直接連 Docker Hub |
| `"local"` | L1 上的 `mvos-registry` 服務；快取在 `/var/lib/mvos-registry`，保留 7 天 |
| `"http(s)://主機[:port]"` | 您自己的 mirror。區網位址請用 IP（guest 用公用 DNS），控制器會自動放行該 IP:port |

- 改完 `rc-service mvos-controller restart`。舊的遠端 IP 放行規則要 `rc-service nftables restart` 才移除。
- mirror 連不上時會退回直接連 Docker Hub。
- 只快取 Docker Hub；`ghcr.io` 等其他 registry 照舊直連。`docker/setup-buildx-action` 建立的獨立 builder 不會用到這個設定。
- 不要在 `/etc/mvos-registry/config.yml` 填上游帳密：該帳號的私有映像會讓所有 job 都拉得到。
- 本機快取只有時間上限沒有容量上限，留意磁碟。

## 4. 寫 workflow

```yaml
jobs:
  build:
    runs-on: mvos                 # 對應 [[repo.pool]] 的 label
    steps:
      - uses: actions/checkout@v4
      - run: make test
      - run: cp out/app.tar.gz "$MVOS_ARTIFACTS_DIR/"
      - run: buildctl build --frontend dockerfile.v0 --local context=. --local dockerfile=. $(mvos-cache-opts app)
```

| 指令 / 變數 | 用途 |
|---|---|
| `$MVOS_ARTIFACTS_DIR` | 放這裡的檔案，job 成功後才進 bucket 的 `artifacts/<runner>/` |
| `buildctl` | 自動連到本 Repo 的 Builder MicroVM |
| `mvos-cache-opts <名稱>` | S3 layer cache 參數 |
| `mvos-s3 object copy ./檔案 "cache/{bucket}/deps/…"` | 語言套件快取。本機路徑要以 `./` 或 `/` 開頭；job 只能寫 `deps/`，其他路徑會被拒絕 |

Guest 是 Ubuntu 24.04，內建 Docker（含 Buildx、Compose）、Node.js 26、gh、git-lfs、cmake 與 C/C++ 工具鏈、Python 3。
`container:`、`services:`、Docker 型 action 可用。Docker 的映像與快取隨 VM 丟棄，每個 job 重新下載；
要跨 job 的層快取，用 `buildctl`（連到 Builder），推到 registry 加 `--output type=image,name=…,push=true`。
要加套件就改 `guest/Dockerfile` 後重建部署包。

## 5. 查結果與排錯

- `mvos-controller status`：控制器狀態、各 pool 的 runner 與排隊數、平台連線錯誤、最近 5 個結果。
  控制器沒在跑或卡住時，結束碼不是 0，可直接給監控用。同樣的資料在 `/var/lib/mvos/status.json`。
- `/var/lib/mvos/results.jsonl`：每個 job 的閘門結果（`passed`、`conclusion`、`timed_out`）。
- `/var/log/mvos/*.log` 每週、`results.jsonl` 每月由 logrotate 輪替（`/etc/logrotate.d/mvos`；太大時提早，每天檢查一次）。
- `/var/lib/mvos/logs/s<slot>.log`：各 slot 最近一台 VM 的序列埠輸出。
- **Runner 一啟動就退出**：`/var/log/mvos/controller.log` 會印出 `the runner quit without running a job` 和它最後的輸出；
  該 pool 會逐步退避重試。留下的 offline 註冊由控制器自動刪除。
- `mvos-controller cleanup`：清掉異常中斷留下的 VM 與網路（服務停止時使用）。

## Guest 環境

Job 在 Ubuntu 24.04 加它自己的 kernel（6.8 generic）上執行，工具清單在 `guest/Dockerfile`，`modprobe` 可用。
AppArmor 是關閉的。要更新 kernel：改 `versions.lock` 的三個 `kernel-*` 行（版本必須一致），重跑 CI-Gate。

## 6. 升級

GitHub 會拒絕太舊的 runner，**至少每 30 天**更新一次：改 `versions.lock` 的 `actions-runner`（版本與 sha256），重跑 `ci-gate/gate.sh`，在 L1 上解開新部署包後再跑一次 `install.sh`（會停止控制器、更新、再啟動；執行中的 job 會中斷，設定檔保留）。
rootfs、kernel、Firecracker 或 CPU（例如改了 VM 的 CPU type 或 flags）改變後，控制器啟動時會自動重新 bake。舊快照留在 `/var/lib/mvos/snapshots/`，可直接刪除。
