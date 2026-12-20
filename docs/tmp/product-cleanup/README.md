# Tauminus · hiện trạng giao diện

[Inventory](inventory.md) · [17 workflow](workflows.md) · [Manifest JSON](manifest.json)

| Thuộc tính | Giá trị |
|---|---|
| Repository | [KKloudTarus/tauminus](https://github.com/KKloudTarus/tauminus) |
| Branch | `docs/product-cleanup-inventory` |
| origin/main | `fb9d4321db4b9c84660e38f50c3fce6bcc5c3270` |
| Thời gian chụp UTC | 2026-12-20T13:57:21.524Z đến 2026-12-20T14:15:59.631Z |
| Môi trường | Windows 10.0.26300 · Chromium 159.0.8154.6 · Playwright 1.65.2, Node v24.21.0, en-US |
| Render | Vite mode e2e, backend giả trong bộ nhớ, device scale factor 1, PNG toàn cửa sổ |
| Tổng | 235 ảnh ở 13 nhóm, 223 dark và 12 light. 73 ID, 65 mục catalog, 70 dòng shortcut, 63 hàng tính năng và 17 luồng |

## Cách đọc bộ ảnh

Mỗi ID trong manifest có đường dẫn tương đối tính từ thư mục này, trạng thái, theme, viewport, backend, timestamp UTC, sourceReferences tính từ root repo và SHA-256 của PNG. capturedAt ở cấp bộ là thời điểm ảnh cuối. Số thứ tự có khoảng trống do loại các lần thử và ảnh trùng. Ví dụ, một ảnh Terminal mặc định được dùng cho cả lúc mở nhóm và sau Discard. Ảnh có scrollTop phản ánh vị trí vùng nội dung Settings theo CSS pixel.

- **Observed in runtime** là trạng thái quan sát trong app thực chạy với fixture, kể cả lỗi và trạng thái trung gian được chủ đích giữ lại. About báo `fb9d4321db4b` và In-memory test storage. Dữ liệu giả gồm tên người dùng, địa chỉ .test, đường dẫn, key fingerprint, nhóm host, máy dev, project và trạng thái CLI. Chuỗi bastion.internal trong help là ví dụ tĩnh của sản phẩm.
- **Verified from source only** là quy tắc đọc từ source, ví dụ ngưỡng responsive và mặc định native. **Not reproduced** đánh dấu kết quả chưa tái hiện. **Not applicable on current main** được ghi cho đường đi không áp dụng trên cấu hình đang xét.
- Settings gồm 12 nhóm App qua 21 khung nhìn và 4 nhóm Host có giá trị riêng qua 7 khung nhìn. Cuộn chồng 112 px hoặc đến đáy. Có cả trạng thái kế thừa, ghi đè, tìm kiếm, reset, Apply, phím trùng, tag, shell, runtime, rules và dependencies. Các mục lưu nội bộ không có hàng UI được ghi riêng.
- Desktop 1440 × 900 là chính. 1280 × 720 có tab tràn, 900 × 700 có Inspector và SFTP. 390 × 844 dùng cờ opt-in trong [môi trường E2E](../../../apps/desktop/.env.e2e). **Not applicable on current main** cho việc tự chuyển sang phone khi chỉ thu nhỏ desktop build không bật cờ. Không suy ra hỗ trợ thiết bị thật.

## Cách chụp và lệnh đã chạy

Checkout sạch theo origin/main. Không thay đổi source, không chèn CSS, không chạy với hồ sơ người dùng. Playwright dùng browser context mới, seed giả, chỉ cho phép request server localhost:1642 và tài nguyên data/blob. Chờ fixture hoặc locator theo bước, document.fonts.ready, hai frame và khoảng chờ bổ sung. Không dùng clipboard hệ thống để dán nội dung. Không cài phần mềm trên host hoặc gửi dữ liệu đến dịch vụ.

Các lệnh chính dưới đây dùng script tạm ngoài Git. Đây là nhật ký thực thi, không phải bộ script kèm theo. Server dùng Vite createServer với mode e2e, host localhost và cache độc lập. Tham chiếu [E2E](../../../apps/desktop/e2e/README.md), [fixtures](../../../apps/desktop/e2e/fixtures/index.ts), [page objects](../../../apps/desktop/e2e/pages/index.ts). Tên script mô tả từng lượt, gồm các lần thử lại với locator phù hợp.

```powershell
git -c credential.helper= -c 'credential.helper=!gh auth git-credential' fetch origin main
git rev-parse origin/main
git switch -c docs/product-cleanup-inventory origin/main
Set-Location apps/desktop
# Tiến trình server riêng
node ../../../audit/server.cjs
# Từ apps/desktop trong tiến trình khác
node --experimental-transform-types ../../../audit/vagent.cjs vagent
node --experimental-transform-types ../../../audit/veditor.cjs veditor
node --experimental-transform-types ../../../audit/vextra.cjs vextra
node --experimental-transform-types ../../../audit/vhistory.cjs vhistory
node --experimental-transform-types ../../../audit/vmore.cjs vmore
node --experimental-transform-types ../../../audit/vnested.cjs vnested
node --experimental-transform-types ../../../audit/vpref.cjs vpref
node --experimental-transform-types ../../../audit/vscope.cjs vscope
node --experimental-transform-types ../../../audit/vsettings.cjs vsettings
node --experimental-transform-types ../../../audit/vsftp.cjs vsftp
node --experimental-transform-types ../../../audit/vssh.cjs vssh
node --experimental-transform-types ../../../audit/vsupp.cjs vsupp
node --experimental-transform-types ../../../audit/vterminal.cjs vterminal
node --experimental-transform-types ../../../audit/vtmux.cjs vtmux
node --experimental-transform-types ../../../audit/vtools.cjs vtools
node --experimental-transform-types ../../../audit/vutility.cjs vutility
node --experimental-transform-types ../../../audit/vwork.cjs vwork
node --experimental-transform-types ../../../audit/zcontrols.cjs zcontrols
node --experimental-transform-types ../../../audit/zdependencies.cjs zdependencies
node --experimental-transform-types ../../../audit/zinstructions.cjs zinstructions
node --experimental-transform-types ../../../audit/zrules.cjs zrules
node --experimental-transform-types ../../../audit/zscroll.cjs zscroll
python ../../../audit/scan.py
python ../../../audit/inventory.py
python ../../../audit/workflows.py
python ../../../audit/verify.py
```

## Ranh giới bằng chứng

| Khu vực | Quan sát và giới hạn |
|---|---|
| Native | Không dùng hồ sơ desktop thật. Chưa kiểm chứng installer, OS dialogs, tray, clipboard, thông báo OS, SSH agent thật, keychain, vault trên đĩa, network, shell hay tmux thật. Windows là OS chạy browser, Linux và bash trong Environment là fixture. |
| Workspace và project | Reload trong browser và attach phiên còn sống đã chụp. Chưa kiểm chứng restart tiến trình native, danh sách recent riêng, chọn lại host, shell hoặc runtime sau khi mất môi trường, hay khôi phục conversation khi agent đã mất. |
| Kết nối | Host key, hai lượt xác thực, preflight, lỗi kết nối, reconnecting và terminal mới đã thấy. Not reproduced cho khôi phục thành công chính tab mất kết nối. Import dừng ở danh sách alias, không đọc SSH config cá nhân. |
| Terminal | Có tô màu bằng Highlight sets, Unicode và ký tự private-use. Chưa xác nhận ANSI do PTY thật phát, syntax highlighting của shell, độ phủ Nerd Font, full-screen TUI hoặc menu terminal riêng khi click phải. Ảnh editor và tab menu là các ngữ cảnh khác. |
| Agent, quyền và updates | Working, Needs input, Completed và Failed do hook giả, không chứng minh tiến trình CLI thật. Dừng ở hướng dẫn cài. Không yêu cầu Full access, không tải bản cập nhật hoặc đồng bộ dữ liệu. |
| SFTP | Upload, download, queue, Keep both và bước đầu chuyển trên phone chạy với file giả. Chưa tái hiện transfer lỗi và retry. [Backend](../../../apps/desktop/src/ipc/fake-files.ts#L82) có failOnce, [cách khởi tạo](../../../apps/desktop/src/ipc/index.ts#L478) không truyền tùy chọn đó. Không có ảnh menu file SFTP riêng sau click phải. |
| Trạng thái ngắn | Có Reconnecting, Connecting, thông báo và xác nhận. Không bao phủ mọi spinner thoáng qua, mọi tổ hợp scope, theme, viewport hoặc mọi nhánh quyền. Không xác nhận xóa dữ liệu. |

## Kiểm tra bộ ảnh

Đọc và giải mã từng PNG, so kích thước với manifest, kiểm tra biến thiên điểm ảnh, rà contact sheet và các cặp gần giống. Đối chiếu hash, tập đường dẫn hai chiều, liên kết tài liệu, file nguồn, ID và phạm vi Git. Rà text hiển thị trong lượt chụp cùng các ảnh thu nhỏ để loại dữ liệu định danh thật và thông tin bí mật. Không kèm DOM dump, traces, profile, dependency hay script.

## Chỉ mục theo nhóm

### 01-workspace · 16 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [workspace-01-workspace-default-dark](screenshots/01-workspace/01-workspace-default-dark.png) | Lần đầu · Home, terminal và status bar | 1440 × 900 |
| [workspace-02-workspace-rail-dark](screenshots/01-workspace/02-workspace-rail-dark.png) | Sidebar thu gọn | 1440 × 900 |
| [workspace-03-app-menu-dark](screenshots/01-workspace/03-app-menu-dark.png) | App menu | 1440 × 900 |
| [workspace-04-palette-dark](screenshots/01-workspace/04-palette-dark.png) | Command palette | 1440 × 900 |
| [workspace-05-new-tab-dark](screenshots/01-workspace/05-new-tab-dark.png) | New tab · launcher | 1440 × 900 |
| [workspace-06-pane-layout-dark](screenshots/01-workspace/06-pane-layout-dark.png) | Pane layout | 1440 × 900 |
| [workspace-07-split-two-dark](screenshots/01-workspace/07-split-two-dark.png) | Hai pane · active/inactive | 1440 × 900 |
| [workspace-08-tab-menu-dark](screenshots/01-workspace/08-tab-menu-dark.png) | Tab context menu | 1440 × 900 |
| [workspace-09-maximized-dark](screenshots/01-workspace/09-maximized-dark.png) | Maximize Pane | 1440 × 900 |
| [workspace-10-split-four-dark](screenshots/01-workspace/10-split-four-dark.png) | Bốn pane trong một tab | 1440 × 900 |
| [workspace-11-broadcast-dark](screenshots/01-workspace/11-broadcast-dark.png) | Broadcast input · bốn pane | 1440 × 900 |
| [workspace-12-broadcast-typing-dark](screenshots/01-workspace/12-broadcast-typing-dark.png) | Soạn lệnh khi broadcast | 1440 × 900 |
| [workspace-15-host-tree-dark](screenshots/01-workspace/15-host-tree-dark.png) | Nhóm host và các project giả | 1440 × 900 |
| [workspace-16-tab-overflow-dark](screenshots/01-workspace/16-tab-overflow-dark.png) | 12 tab · thanh tab tràn | 1440 × 900 |
| [workspace-17-small-many-tabs-dark](screenshots/01-workspace/17-small-many-tabs-dark.png) | 1280 · danh sách nhiều tab | 1280 × 720 |
| [workspace-18-after-reload-dark](screenshots/01-workspace/18-after-reload-dark.png) | Sau reload · so sánh trạng thái tab | 1280 × 720 |

### 02-hosts · 28 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [hosts-01-add-host-dark](screenshots/02-hosts/01-add-host-dark.png) | Add host · Create connection | 1440 × 900 |
| [hosts-02-quick-connect-dark](screenshots/02-hosts/02-quick-connect-dark.png) | Quick connect · SSH | 1440 × 900 |
| [hosts-03-verify-host-dark](screenshots/02-hosts/03-verify-host-dark.png) | Verify identity · fingerprint giả lập | 1440 × 900 |
| [hosts-04-authentication-dark](screenshots/02-hosts/04-authentication-dark.png) | Hộp Password trước khi nhập | 1440 × 900 |
| [hosts-05-preflight-dark](screenshots/02-hosts/05-preflight-dark.png) | Kết quả kiểm tra môi trường | 1440 × 900 |
| [hosts-06-host-options-dark](screenshots/02-hosts/06-host-options-dark.png) | Tùy chọn sau kiểm tra | 1440 × 900 |
| [hosts-07-ssh-open-dark](screenshots/02-hosts/07-ssh-open-dark.png) | Open prompt · xác nhận lại fingerprint khi mở phiên | 1440 × 900 |
| [hosts-09-ssh-edit-dark](screenshots/02-hosts/09-ssh-edit-dark.png) | Edit prompt · Host tools | 1440 × 900 |
| [hosts-12-import-dark](screenshots/02-hosts/12-import-dark.png) | Add host · File or cloud | 1440 × 900 |
| [hosts-15-saved-host-dark](screenshots/02-hosts/15-saved-host-dark.png) | Lab chưa kết nối | 1440 × 900 |
| [hosts-16-host-menu-dark](screenshots/02-hosts/16-host-menu-dark.png) | Menu của Lab | 1440 × 900 |
| [hosts-17-failed-dark](screenshots/02-hosts/17-failed-dark.png) | Lab · kết nối thất bại | 1440 × 900 |
| [hosts-20-build-saved-dark](screenshots/02-hosts/20-build-saved-dark.png) | Build lab · chưa kết nối | 1440 × 900 |
| [hosts-21-saved-menu-dark](screenshots/02-hosts/21-saved-menu-dark.png) | Actions for Build lab | 1440 × 900 |
| [hosts-22-build-shell-dark](screenshots/02-hosts/22-build-shell-dark.png) | Terminal · sau Connect | 1440 × 900 |
| [hosts-26-auth-method-dark](screenshots/02-hosts/26-auth-method-dark.png) | Authentication · Method | 1440 × 900 |
| [hosts-27-advanced-dark](screenshots/02-hosts/27-advanced-dark.png) | Advanced · SSH | 1440 × 900 |
| [hosts-28-ssh-config-dark](screenshots/02-hosts/28-ssh-config-dark.png) | Import from SSH config | 1440 × 900 |
| [hosts-30-reconnect-offline-dark](screenshots/02-hosts/30-reconnect-offline-dark.png) | Reconnecting · input bị khóa | 1440 × 900 |
| [hosts-31-reconnect-check-dark](screenshots/02-hosts/31-reconnect-check-dark.png) | Reconnect host · Check failed, còn màn hình cache | 1440 × 900 |
| [hosts-32-reconnect-terminal-dark](screenshots/02-hosts/32-reconnect-terminal-dark.png) | New terminal · phiên mới bên cạnh tab cũ | 1440 × 900 |
| [hosts-35-ssh-aliases-dark](screenshots/02-hosts/35-ssh-aliases-dark.png) | Alias từ SSH config giả · chưa nhập | 1440 × 900 |
| [hosts-40-ssh-password-dark](screenshots/02-hosts/40-ssh-password-dark.png) | Xác thực của phiên SSH sau wizard | 1440 × 900 |
| [hosts-41-ssh-usable-dark](screenshots/02-hosts/41-ssh-usable-dark.png) | Prompt sẵn sàng | 1440 × 900 |
| [hosts-42-ssh-echo-dark](screenshots/02-hosts/42-ssh-echo-dark.png) | Chạy echo để xác nhận phiên nhận input | 1440 × 900 |
| [hosts-43-ssh-actions-dark](screenshots/02-hosts/43-ssh-actions-dark.png) | Menu host đã kết nối | 1440 × 900 |
| [hosts-46-edit-lab-dark](screenshots/02-hosts/46-edit-lab-dark.png) | Edit Lab · host chưa kết nối | 1440 × 900 |
| [hosts-47-edit-host-part-1-dark](screenshots/02-hosts/47-edit-host-part-1-dark.png) | Edit Lab · phần dưới | 1440 × 900 |

### 03-terminal · 15 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [terminal-01-unicode-dark](screenshots/03-terminal/01-unicode-dark.png) | Local shell · tiếng Việt, CJK và ký tự vùng private use | 1440 × 900 |
| [terminal-02-long-command-dark](screenshots/03-terminal/02-long-command-dark.png) | Lệnh và output xuống dòng | 1440 × 900 |
| [terminal-03-command-blocks-dark](screenshots/03-terminal/03-command-blocks-dark.png) | Shell integration · lệnh lỗi | 1440 × 900 |
| [terminal-04-terminal-search-dark](screenshots/03-terminal/04-terminal-search-dark.png) | Find in terminal · module | 1440 × 900 |
| [terminal-05-completion-dark](screenshots/03-terminal/05-completion-dark.png) | Git completion | 1440 × 900 |
| [terminal-06-selection-dark](screenshots/03-terminal/06-selection-dark.png) | Chọn bằng chuột trong xterm | 1440 × 900 |
| [terminal-10-ssh-production-dark](screenshots/03-terminal/10-ssh-production-dark.png) | SSH · prod · prompt giả | 1440 × 900 |
| [terminal-11-paste-dark](screenshots/03-terminal/11-paste-dark.png) | Multiline paste · ClipboardEvent giả lập | 1440 × 900 |
| [terminal-13-long-output-dark](screenshots/03-terminal/13-long-output-dark.png) | 44 lệnh echo · cuối buffer | 1440 × 900 |
| [terminal-14-scrollback-dark](screenshots/03-terminal/14-scrollback-dark.png) | Scrollback · cuộn lên | 1440 × 900 |
| [terminal-16-history-suggestion-dark](screenshots/03-terminal/16-history-suggestion-dark.png) | Gợi ý history, recording và broadcast | 1440 × 900 |
| [terminal-17-suggestion-accepted-dark](screenshots/03-terminal/17-suggestion-accepted-dark.png) | Sau phím End | 1440 × 900 |
| [terminal-19-terminal-zoom-dark](screenshots/03-terminal/19-terminal-zoom-dark.png) | Sau Increase terminal font size | 1440 × 900 |
| [terminal-20-zoom-settings-dark](screenshots/03-terminal/20-zoom-settings-dark.png) | Font size sau lệnh zoom | 1440 × 900 |
| [terminal-25-ansi-highlight-dark](screenshots/03-terminal/25-ansi-highlight-dark.png) | Highlight sets · ANSI Yellow trên ERROR và FAILED | 1440 × 900 |

### 04-settings · 66 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [settings-01-settings-appearance-app-01-dark](screenshots/04-settings/01-settings-appearance-app-01-dark.png) | Appearance & preferences · App · 1 | 1440 × 900 |
| [settings-01-settings-appearance-app-02-dark](screenshots/04-settings/01-settings-appearance-app-02-dark.png) | Appearance & preferences · App · 2 | 1440 × 900 |
| [settings-02-settings-workspace-app-01-dark](screenshots/04-settings/02-settings-workspace-app-01-dark.png) | Workspace & navigation · App · 1 | 1440 × 900 |
| [settings-03-settings-terminal-app-01-dark](screenshots/04-settings/03-settings-terminal-app-01-dark.png) | Terminal · App · 1 | 1440 × 900 |
| [settings-03-settings-terminal-app-02-dark](screenshots/04-settings/03-settings-terminal-app-02-dark.png) | Terminal · App · 2 | 1440 × 900 |
| [settings-04-settings-connections-app-01-dark](screenshots/04-settings/04-settings-connections-app-01-dark.png) | Connections & hosts · App · 1 | 1440 × 900 |
| [settings-05-settings-agents-app-01-dark](screenshots/04-settings/05-settings-agents-app-01-dark.png) | Agents & sessions · App · 1 | 1440 × 900 |
| [settings-05-settings-agents-app-02-dark](screenshots/04-settings/05-settings-agents-app-02-dark.png) | Agents & sessions · App · 2 | 1440 × 900 |
| [settings-06-settings-files-app-01-dark](screenshots/04-settings/06-settings-files-app-01-dark.png) | Files & transfers · App · 1 | 1440 × 900 |
| [settings-07-settings-notifications-app-01-dark](screenshots/04-settings/07-settings-notifications-app-01-dark.png) | Notifications · App · 1 | 1440 × 900 |
| [settings-07-settings-notifications-app-02-dark](screenshots/04-settings/07-settings-notifications-app-02-dark.png) | Notifications · App · 2 | 1440 × 900 |
| [settings-08-settings-shortcuts-app-01-dark](screenshots/04-settings/08-settings-shortcuts-app-01-dark.png) | Keyboard shortcuts · App · 1 | 1440 × 900 |
| [settings-08-settings-shortcuts-app-02-dark](screenshots/04-settings/08-settings-shortcuts-app-02-dark.png) | Keyboard shortcuts · App · 2 | 1440 × 900 |
| [settings-08-settings-shortcuts-app-03-dark](screenshots/04-settings/08-settings-shortcuts-app-03-dark.png) | Keyboard shortcuts · App · 3 | 1440 × 900 |
| [settings-08-settings-shortcuts-app-04-dark](screenshots/04-settings/08-settings-shortcuts-app-04-dark.png) | Keyboard shortcuts · App · 4 | 1440 × 900 |
| [settings-08-settings-shortcuts-app-05-dark](screenshots/04-settings/08-settings-shortcuts-app-05-dark.png) | Keyboard shortcuts · App · 5 | 1440 × 900 |
| [settings-09-settings-security-app-01-dark](screenshots/04-settings/09-settings-security-app-01-dark.png) | Security, vault & sync · App · 1 | 1440 × 900 |
| [settings-10-settings-history-app-01-dark](screenshots/04-settings/10-settings-history-app-01-dark.png) | History & recordings · App · 1 | 1440 × 900 |
| [settings-10-settings-history-app-02-dark](screenshots/04-settings/10-settings-history-app-02-dark.png) | History & recordings · App · 2 | 1440 × 900 |
| [settings-11-settings-updates-app-01-dark](screenshots/04-settings/11-settings-updates-app-01-dark.png) | Updates & dependencies · App · 1 | 1440 × 900 |
| [settings-12-settings-about-app-01-dark](screenshots/04-settings/12-settings-about-app-01-dark.png) | About & diagnostics · App · 1 | 1440 × 900 |
| [settings-23-settings-terminal-host-01-dark](screenshots/04-settings/23-settings-terminal-host-01-dark.png) | Terminal · Host Lab · History suggestions đã override | 1440 × 900 |
| [settings-24-settings-connections-host-01-dark](screenshots/04-settings/24-settings-connections-host-01-dark.png) | Connections & hosts · Host · 1 | 1440 × 900 |
| [settings-24-settings-connections-host-02-dark](screenshots/04-settings/24-settings-connections-host-02-dark.png) | Connections & hosts · Host · 2 | 1440 × 900 |
| [settings-25-settings-agents-host-01-dark](screenshots/04-settings/25-settings-agents-host-01-dark.png) | Agents & sessions · Host · 1 | 1440 × 900 |
| [settings-25-settings-agents-host-02-dark](screenshots/04-settings/25-settings-agents-host-02-dark.png) | Agents & sessions · Host · 2 | 1440 × 900 |
| [settings-27-settings-notifications-host-01-dark](screenshots/04-settings/27-settings-notifications-host-01-dark.png) | Notifications · Host · 1 | 1440 × 900 |
| [settings-27-settings-notifications-host-02-dark](screenshots/04-settings/27-settings-notifications-host-02-dark.png) | Notifications · Host · 2 | 1440 × 900 |
| [settings-40-scope-app-dark](screenshots/04-settings/40-scope-app-dark.png) | App · có host Lab | 1440 × 900 |
| [settings-41-scope-list-dark](screenshots/04-settings/41-scope-list-dark.png) | Scope · danh sách | 1440 × 900 |
| [settings-42-scope-lab-dark](screenshots/04-settings/42-scope-lab-dark.png) | Host · Lab | 1440 × 900 |
| [settings-43-scope-inherited-dark](screenshots/04-settings/43-scope-inherited-dark.png) | Host · Inherited | 1440 × 900 |
| [settings-44-override-enabled-dark](screenshots/04-settings/44-override-enabled-dark.png) | Bật Override | 1440 × 900 |
| [settings-51-font-menu-dark](screenshots/04-settings/51-font-menu-dark.png) | Terminal font · lựa chọn | 1440 × 900 |
| [settings-52-font-changed-dark](screenshots/04-settings/52-font-changed-dark.png) | Terminal font · sau chọn | 1440 × 900 |
| [settings-53-reset-dark](screenshots/04-settings/53-reset-dark.png) | Reset · xác nhận | 1440 × 900 |
| [settings-56-runtime-menu-dark](screenshots/04-settings/56-runtime-menu-dark.png) | Default runtime | 1440 × 900 |
| [settings-57-runtime-pending-dark](screenshots/04-settings/57-runtime-pending-dark.png) | tmux · sau khi chọn | 1440 × 900 |
| [settings-58-runtime-apply-dark](screenshots/04-settings/58-runtime-apply-dark.png) | tmux · Apply | 1440 × 900 |
| [settings-61-shortcut-edit-dark](screenshots/04-settings/61-shortcut-edit-dark.png) | Ghi tổ hợp phím | 1440 × 900 |
| [settings-62-shortcut-saved-dark](screenshots/04-settings/62-shortcut-saved-dark.png) | New local terminal · Ctrl+Alt+N | 1440 × 900 |
| [settings-63-shortcut-conflict-dark](screenshots/04-settings/63-shortcut-conflict-dark.png) | Close tab · phím đã gán | 1440 × 900 |
| [settings-64-shortcut-reserved-dark](screenshots/04-settings/64-shortcut-reserved-dark.png) | Ctrl+R · Reverse search | 1440 × 900 |
| [settings-66-search-font-dark](screenshots/04-settings/66-search-font-dark.png) | Tìm font | 1440 × 900 |
| [settings-67-search-empty-dark](screenshots/04-settings/67-search-empty-dark.png) | Không có kết quả | 1440 × 900 |
| [settings-68-environment-dark](screenshots/04-settings/68-environment-dark.png) | Check environment · This computer | 1440 × 900 |
| [settings-70-scrollback-edit-dark](screenshots/04-settings/70-scrollback-edit-dark.png) | Scrollback lines · bản nháp | 1440 × 900 |
| [settings-72-scrollback-apply-dark](screenshots/04-settings/72-scrollback-apply-dark.png) | Sau Apply | 1440 × 900 |
| [settings-75-environment-results-dark](screenshots/04-settings/75-environment-results-dark.png) | Environment · đã kiểm tra | 1440 × 900 |
| [settings-76-install-confirm-dark](screenshots/04-settings/76-install-confirm-dark.png) | Install Herdr Core · chỉ dẫn cài thủ công | 1440 × 900 |
| [settings-76-missing-agents-dark](screenshots/04-settings/76-missing-agents-dark.png) | Agent CLI vắng mặt | 1440 × 900 |
| [settings-81-update-status-dark](screenshots/04-settings/81-update-status-dark.png) | Fake update · status bar | 1440 × 900 |
| [settings-82-update-offer-dark](screenshots/04-settings/82-update-offer-dark.png) | Application update · chưa tải | 1440 × 900 |
| [settings-86-ui-font-dark](screenshots/04-settings/86-ui-font-dark.png) | Interface font · dropdown | 1440 × 900 |
| [settings-87-terminal-colours-dark](screenshots/04-settings/87-terminal-colours-dark.png) | Colour scheme · dropdown | 1440 × 900 |
| [settings-88-editor-indent-dark](screenshots/04-settings/88-editor-indent-dark.png) | Editor indent · menu | 1440 × 900 |
| [settings-90-diagnostic-report-dark](screenshots/04-settings/90-diagnostic-report-dark.png) | View diagnostics · báo cáo giả | 1440 × 900 |
| [settings-96-history-scope-dark](screenshots/04-settings/96-history-scope-dark.png) | Delete scope · các phạm vi | 1440 × 900 |
| [settings-97-invalid-rule-dark](screenshots/04-settings/97-invalid-rule-dark.png) | Highlight sets · lỗi pattern | 1440 × 900 |
| [settings-98-rule-editor-dark](screenshots/04-settings/98-rule-editor-dark.png) | New set · Rule 1 | 1440 × 900 |
| [settings-99-highlight-sets-dark](screenshots/04-settings/99-highlight-sets-dark.png) | Apply Errors to every session | 1440 × 900 |
| [settings-100-host-tag-dark](screenshots/04-settings/100-host-tag-dark.png) | Lab · Tag text và Tag colour | 1440 × 900 |
| [settings-101-host-dependencies-dark](screenshots/04-settings/101-host-dependencies-dark.png) | Host dependencies · Lab | 1440 × 900 |
| [settings-102-shell-selector-dark](screenshots/04-settings/102-shell-selector-dark.png) | Default shell · sau Check environment | 1440 × 900 |
| [settings-104-dependencies-end-dark](screenshots/04-settings/104-dependencies-end-dark.png) | Host dependencies · cuối danh sách | 1440 × 900 |
| [settings-105-codex-instructions-dark](screenshots/04-settings/105-codex-instructions-dark.png) | Codex · hướng dẫn ở cuối danh sách | 1440 × 900 |

### 05-projects · 13 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [projects-03-project-add-dark](screenshots/05-projects/03-project-add-dark.png) | Add project · folder trống | 1440 × 900 |
| [projects-03-project-add-light](screenshots/05-projects/03-project-add-light.png) | Add project · folder trống | 1440 × 900 |
| [projects-04-project-ready-dark](screenshots/05-projects/04-project-ready-dark.png) | Kiểm tra /demo và tên Atlas | 1440 × 900 |
| [projects-04-project-ready-light](screenshots/05-projects/04-project-ready-light.png) | Kiểm tra /demo và tên Atlas | 1440 × 900 |
| [projects-06-project-actions-dark](screenshots/05-projects/06-project-actions-dark.png) | Actions for Atlas | 1440 × 900 |
| [projects-07-project-change-dark](screenshots/05-projects/07-project-change-dark.png) | Change path of Atlas | 1440 × 900 |
| [projects-11-project-launcher-dark](screenshots/05-projects/11-project-launcher-dark.png) | Project launcher | 1440 × 900 |
| [projects-12-web-preview-dark](screenshots/05-projects/12-web-preview-dark.png) | Web preview · chưa có dịch vụ | 1440 × 900 |
| [projects-13-new-forward-dark](screenshots/05-projects/13-new-forward-dark.png) | Add forward từ Web preview | 1440 × 900 |
| [projects-19-session-tab-menu-dark](screenshots/05-projects/19-session-tab-menu-dark.png) | Tab SSH · menu phiên | 1440 × 900 |
| [projects-21-tmux-ops-dark](screenshots/05-projects/21-tmux-ops-dark.png) | Attach tmux session ops · 6 windows | 1440 × 900 |
| [projects-22-session-submenu-dark](screenshots/05-projects/22-session-submenu-dark.png) | Session · menu tab tmux | 1440 × 900 |
| [projects-24-session-assignment-dark](screenshots/05-projects/24-session-assignment-dark.png) | Assign · chọn project cho session | 1440 × 900 |

### 06-agents · 13 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [agents-01-connected-dark](screenshots/06-agents/01-connected-dark.png) | demo · preflight giả đã hoàn thành | 1440 × 900 |
| [agents-02-project-dark](screenshots/06-agents/02-project-dark.png) | sample · project đang chọn | 1440 × 900 |
| [agents-03-launcher-dark](screenshots/06-agents/03-launcher-dark.png) | New tab · lựa chọn CLI | 1440 × 900 |
| [agents-04-agent-started-dark](screenshots/06-agents/04-agent-started-dark.png) | Codex · tab mới | 1440 × 900 |
| [agents-05-actions-dark](screenshots/06-agents/05-actions-dark.png) | Agent actions | 1440 × 900 |
| [agents-06-working-dark](screenshots/06-agents/06-working-dark.png) | Working · fake hook | 1440 × 900 |
| [agents-07-waiting-dark](screenshots/06-agents/07-waiting-dark.png) | Needs input · permission | 1440 × 900 |
| [agents-08-detach-dialog-dark](screenshots/06-agents/08-detach-dialog-dark.png) | Close · session tmux | 1440 × 900 |
| [agents-09-detached-dark](screenshots/06-agents/09-detached-dark.png) | Đã detach, agent vẫn có trong Agents | 1440 × 900 |
| [agents-10-reattached-dark](screenshots/06-agents/10-reattached-dark.png) | Mở lại tab từ Agents · Needs input | 1440 × 900 |
| [agents-11-completed-dark](screenshots/06-agents/11-completed-dark.png) | Completed · unseen | 1440 × 900 |
| [agents-12-failed-dark](screenshots/06-agents/12-failed-dark.png) | Failed · fake hook | 1440 × 900 |
| [agents-20-agent-inventory-dark](screenshots/06-agents/20-agent-inventory-dark.png) | Agent CLIs · sau Rescan | 1440 × 900 |

### 07-files · 23 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [files-01-files-menu-dark](screenshots/07-files/01-files-menu-dark.png) | Archive · menu | 1440 × 900 |
| [files-02-sftp-offline-dark](screenshots/07-files/02-sftp-offline-dark.png) | SFTP · chưa duyệt đích | 1440 × 900 |
| [files-03-sftp-ready-dark](screenshots/07-files/03-sftp-ready-dark.png) | Hai danh sách thư mục | 1440 × 900 |
| [files-04-upload-selection-dark](screenshots/07-files/04-upload-selection-dark.png) | Source · chọn notes.txt | 1440 × 900 |
| [files-05-upload-result-dark](screenshots/07-files/05-upload-result-dark.png) | Destination có notes.txt | 1440 × 900 |
| [files-06-transfer-queue-dark](screenshots/07-files/06-transfer-queue-dark.png) | Transfers · hàng đợi | 1440 × 900 |
| [files-07-second-selection-dark](screenshots/07-files/07-second-selection-dark.png) | Source · chọn thêm photos | 1440 × 900 |
| [files-08-conflict-dark](screenshots/07-files/08-conflict-dark.png) | Resolve name conflicts | 1440 × 900 |
| [files-09-keep-both-dark](screenshots/07-files/09-keep-both-dark.png) | Keep both all · trước khi tiếp tục | 1440 × 900 |
| [files-10-conflict-result-dark](screenshots/07-files/10-conflict-result-dark.png) | Destination · giữ cả hai bản | 1440 × 900 |
| [files-11-download-selection-dark](screenshots/07-files/11-download-selection-dark.png) | Chọn app.log ở Destination | 1440 × 900 |
| [files-12-download-complete-dark](screenshots/07-files/12-download-complete-dark.png) | app.log có trong Source | 1440 × 900 |
| [files-15-sftp-900-dark](screenshots/07-files/15-sftp-900-dark.png) | SFTP · 900 px | 900 × 700 |
| [files-16-sftp-connected-900-dark](screenshots/07-files/16-sftp-connected-900-dark.png) | SFTP · kết nối 900 px | 900 × 700 |
| [files-18-sftp-1440-light](screenshots/07-files/18-sftp-1440-light.png) | SFTP · 1440 px | 1440 × 900 |
| [files-19-sftp-connected-1440-light](screenshots/07-files/19-sftp-connected-1440-light.png) | SFTP · kết nối 1440 px | 1440 × 900 |
| [files-22-project-folder-menu-dark](screenshots/07-files/22-project-folder-menu-dark.png) | Project folder actions | 1440 × 900 |
| [files-23-new-file-dark](screenshots/07-files/23-new-file-dark.png) | Tạo overview.ts | 1440 × 900 |
| [files-24-file-actions-dark](screenshots/07-files/24-file-actions-dark.png) | Menu của overview.ts | 1440 × 900 |
| [files-25-file-preview-dark](screenshots/07-files/25-file-preview-dark.png) | Tab xem trước | 1440 × 900 |
| [files-26-editor-unsaved-dark](screenshots/07-files/26-editor-unsaved-dark.png) | TypeScript · thay đổi chưa lưu | 1440 × 900 |
| [files-27-editor-saved-dark](screenshots/07-files/27-editor-saved-dark.png) | TypeScript · sau Ctrl+S | 1440 × 900 |
| [files-28-editor-settings-dark](screenshots/07-files/28-editor-settings-dark.png) | Files & transfers khi editor mở | 1440 × 900 |

### 08-inspector · 9 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [inspector-01-files-tree-dark](screenshots/08-inspector/01-files-tree-dark.png) | Atlas · Files sau Add project | 1440 × 900 |
| [inspector-01-files-tree-light](screenshots/08-inspector/01-files-tree-light.png) | Atlas · Files sau Add project | 1440 × 900 |
| [inspector-02-ports-dark](screenshots/08-inspector/02-ports-dark.png) | Ports · Atlas | 1440 × 900 |
| [inspector-02-ports-light](screenshots/08-inspector/02-ports-light.png) | Ports · Atlas | 1440 × 900 |
| [inspector-03-changes-dark](screenshots/08-inspector/03-changes-dark.png) | Changes · Draft pull request | 1440 × 900 |
| [inspector-03-changes-light](screenshots/08-inspector/03-changes-light.png) | Changes · Draft pull request | 1440 × 900 |
| [inspector-04-git-unversioned-dark](screenshots/08-inspector/04-git-unversioned-dark.png) | Unversioned Files | 1440 × 900 |
| [inspector-05-git-included-dark](screenshots/08-inspector/05-git-included-dark.png) | Đã chọn new notes.txt | 1440 × 900 |
| [inspector-06-git-diff-dark](screenshots/08-inspector/06-git-diff-dark.png) | Working tree diff | 1440 × 900 |

### 09-host-tools · 13 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [host-tools-01-host-tools-hosts-dark](screenshots/09-host-tools/01-host-tools-hosts-dark.png) | Hosts · Host tools | 1440 × 900 |
| [host-tools-02-host-tools-sftp-dark](screenshots/09-host-tools/02-host-tools-sftp-dark.png) | SFTP · Host tools | 1440 × 900 |
| [host-tools-03-host-tools-keys-vaults-dark](screenshots/09-host-tools/03-host-tools-keys-vaults-dark.png) | Keys & vaults · Host tools | 1440 × 900 |
| [host-tools-04-host-tools-tunnels-dark](screenshots/09-host-tools/04-host-tools-tunnels-dark.png) | Tunnels · Host tools | 1440 × 900 |
| [host-tools-05-host-tools-terminal-tools-dark](screenshots/09-host-tools/05-host-tools-terminal-tools-dark.png) | Terminal tools · Host tools | 1440 × 900 |
| [host-tools-10-target-dark](screenshots/09-host-tools/10-target-dark.png) | Target host · chọn đích | 1440 × 900 |
| [host-tools-11-tunnel-invalid-dark](screenshots/09-host-tools/11-tunnel-invalid-dark.png) | New tunnel · trường bắt buộc | 1440 × 900 |
| [host-tools-12-tunnel-form-dark](screenshots/09-host-tools/12-tunnel-form-dark.png) | Local forward · trước Save | 1440 × 900 |
| [host-tools-13-tunnel-saved-dark](screenshots/09-host-tools/13-tunnel-saved-dark.png) | Preview · đã lưu trong fake | 1440 × 900 |
| [host-tools-15-snippet-form-dark](screenshots/09-host-tools/15-snippet-form-dark.png) | New snippet · đã điền | 1440 × 900 |
| [host-tools-16-snippets-dark](screenshots/09-host-tools/16-snippets-dark.png) | Operations · Run/Paste | 1440 × 900 |
| [host-tools-18-sidebar-actions-dark](screenshots/09-host-tools/18-sidebar-actions-dark.png) | More sidebar actions | 1440 × 900 |
| [host-tools-19-hosts-actions-dark](screenshots/09-host-tools/19-hosts-actions-dark.png) | More host actions | 1440 × 900 |

### 10-history · 16 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [history-01-history-origin-dark](screenshots/10-history/01-history-origin-dark.png) | Hai lệnh đã chạy · vault mở | 1440 × 900 |
| [history-02-history-list-dark](screenshots/10-history/02-history-list-dark.png) | History · Commands | 1440 × 900 |
| [history-03-history-search-dark](screenshots/10-history/03-history-search-dark.png) | Lọc audit | 1440 × 900 |
| [history-04-history-output-dark](screenshots/10-history/04-history-output-dark.png) | Xem output | 1440 × 900 |
| [history-05-history-reuse-dark](screenshots/10-history/05-history-reuse-dark.png) | Đã chèn, chưa chạy | 1440 × 900 |
| [history-06-palette-start-dark](screenshots/10-history/06-palette-start-dark.png) | Palette · start | 1440 × 900 |
| [history-07-command-start-dark](screenshots/10-history/07-command-start-dark.png) | Record this pane, or stop recording it | 1440 × 900 |
| [history-08-recording-dark](screenshots/10-history/08-recording-dark.png) | Chỉ báo đang ghi | 1440 × 900 |
| [history-09-recording-output-dark](screenshots/10-history/09-recording-output-dark.png) | Nội dung đã ghi | 1440 × 900 |
| [history-10-palette-stop-dark](screenshots/10-history/10-palette-stop-dark.png) | Palette · stop | 1440 × 900 |
| [history-11-command-stop-dark](screenshots/10-history/11-command-stop-dark.png) | Record this pane, or stop recording it | 1440 × 900 |
| [history-12-recording-stopped-dark](screenshots/10-history/12-recording-stopped-dark.png) | Dừng ghi | 1440 × 900 |
| [history-13-palette-logs-dark](screenshots/10-history/13-palette-logs-dark.png) | Palette sau khi dừng ghi | 1440 × 900 |
| [history-14-command-logs-dark](screenshots/10-history/14-command-logs-dark.png) | Recordings: play back recorded sessions | 1440 × 900 |
| [history-15-session-logs-dark](screenshots/10-history/15-session-logs-dark.png) | Session logs | 1440 × 900 |
| [history-16-player-dark](screenshots/10-history/16-player-dark.png) | Recording player | 1440 × 900 |

### 11-security · 5 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [security-01-vault-create-dark](screenshots/11-security/01-vault-create-dark.png) | Vault · trước khi tạo | 1440 × 900 |
| [security-02-vault-open-dark](screenshots/11-security/02-vault-open-dark.png) | Vault · sau khởi tạo bộ nhớ tạm | 1440 × 900 |
| [security-04-known-hosts-dark](screenshots/11-security/04-known-hosts-dark.png) | Known hosts · kho trống | 1440 × 900 |
| [security-06-sync-ready-dark](screenshots/11-security/06-sync-ready-dark.png) | Sync sau khi tạo Vault | 1440 × 900 |
| [security-07-sync-choose-dark](screenshots/11-security/07-sync-choose-dark.png) | Sync · nguồn thư mục giả | 1440 × 900 |

### 12-dialogs · 4 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [dialogs-01-disabled-tip-dark](screenshots/12-dialogs/01-disabled-tip-dark.png) | Locate opened file · lý do vô hiệu | 1440 × 900 |
| [dialogs-02-app-tooltip-dark](screenshots/12-dialogs/02-app-tooltip-dark.png) | Tooltip dưới app menu | 1440 × 900 |
| [dialogs-03-shortcut-tooltip-dark](screenshots/12-dialogs/03-shortcut-tooltip-dark.png) | Tooltip Collapse sidebar và shortcut | 1440 × 900 |
| [dialogs-05-history-delete-dark](screenshots/12-dialogs/05-history-delete-dark.png) | Delete history · chỉ mở xác nhận | 1440 × 900 |

### 13-responsive · 14 ảnh

| Ảnh | Trạng thái | Viewport |
|---|---|---|
| [responsive-01-desktop-1440-light](screenshots/13-responsive/01-desktop-1440-light.png) | Cửa sổ 1440 px | 1440 × 900 |
| [responsive-02-settings-light](screenshots/13-responsive/02-settings-light.png) | Appearance & preferences | 1440 × 900 |
| [responsive-03-terminal-light](screenshots/13-responsive/03-terminal-light.png) | Terminal preferences | 1440 × 900 |
| [responsive-04-desktop-1280-dark](screenshots/13-responsive/04-desktop-1280-dark.png) | Cửa sổ 1280 px | 1280 × 720 |
| [responsive-06-desktop-900-dark](screenshots/13-responsive/06-desktop-900-dark.png) | Cửa sổ 900 px | 900 × 700 |
| [responsive-06-desktop-900-light](screenshots/13-responsive/06-desktop-900-light.png) | Cửa sổ 900 px | 900 × 700 |
| [responsive-07-inspector-900-dark](screenshots/13-responsive/07-inspector-900-dark.png) | Inspector dạng sheet | 900 × 700 |
| [responsive-07-inspector-900-light](screenshots/13-responsive/07-inspector-900-light.png) | Inspector dạng sheet | 900 × 700 |
| [responsive-10-desktop-390-dark](screenshots/13-responsive/10-desktop-390-dark.png) | Phone · Terminal trong E2E | 390 × 844 |
| [responsive-11-phone-hosts-dark](screenshots/13-responsive/11-phone-hosts-dark.png) | Phone · Hosts | 390 × 844 |
| [responsive-12-phone-agents-dark](screenshots/13-responsive/12-phone-agents-dark.png) | Phone · Agents | 390 × 844 |
| [responsive-13-phone-more-dark](screenshots/13-responsive/13-phone-more-dark.png) | Phone · More | 390 × 844 |
| [responsive-15-phone-queue-dark](screenshots/13-responsive/15-phone-queue-dark.png) | Transfers · lịch sử từ desktop | 390 × 844 |
| [responsive-16-phone-transfer-dark](screenshots/13-responsive/16-phone-transfer-dark.png) | New transfer · Source | 390 × 844 |
