# PS Touch 0.53.38 → 0.53.39 交接文档（紧急交接）

## 0. 一句话现状
- 分支：`handoff/0.53.39-wip`（从远端 main `2a30e52` 拉出，叠加了本地 0.53.31~0.53.38 全部未推送改动 + 0.53.39 半成品改动）。
- **最后一个稳定可安装的测试包（0.53.38）**：源码对应本地改 0.53.39 之前的状态；产物名为 `PSTouch-0.53.38-测试包-组拖拽排序与落位修复-arm64-v8a.apk`。
- **当前推送的源码状态**：0.53.39 的三项需求**代码已基本写完并编译通过**，但还有个别单元测试断言在调试中（见第 3 节），接手后先跑测试、修完再打包。**没有推送 GitHub main，也没有替换线上 Release。**
- 仓库远端目录 = 本地 `tracedraw/` 子目录的扁平根（如远端 `apps/tracedraw/src/pstouch.rs` 对应本地 `tracedraw/apps/tracedraw/src/pstouch.rs`）。主代码几乎全在 `apps/tracedraw/src/pstouch.rs`（约 3 万多行）。

## 1. 打包与签名（重要）
- 打包命令（在 `tracedraw/` 目录执行）：
  ```bash
  ANDROID_NDK_HOME=/opt/android-ndk-r28c ANDROID_HOME=/opt/android-sdk sh scripts/android/build.sh
  ```
  产物：`dist-android/tracedraw-0.53.0-android-arm64-v8a-debug.apk`（版本号由 Cargo.toml / build.sh 内逻辑决定，APK 文件名一直是 0.53.0，对外按测试包编号 0.53.xx 重命名即可）。
- **APK 签名用的就是标准 Android Debug 签名**（不是发布证书）：
  - 脚本位置：`scripts/android/build.sh` 第 134–153 行。
  - 默认 keystore 路径：`~/.android/debug.keystore`（可用环境变量 `ANDROID_DEBUG_KEYSTORE` 覆盖）。
  - 本仓库根目录已附带一份正在用的 **`debug.keystore`**（接手的机器请复制到 `~/.android/debug.keystore`，否则本机新生成的 debug key 指纹不同，**覆盖安装旧测试包会报签名冲突，需先卸载旧包**）。
  - storepass：`android`；keypass：`android`；alias：`androiddebugkey`；格式 PKCS12（keytool 生成 RSA 2048）。
  - SHA-256 指纹：`8F:06:1A:83:A0:85:38:EB:FB:A2:D9:A9:26:11:A2:98:6A:5D:A7:4D:BB:A5:B6:57:CB:AA:22:4D:56:86:6E:58`
  - 签名命令：`apksigner sign --ks <ks> --ks-pass pass:android --key-pass pass:android --ks-key-alias androiddebugkey`（前置 `zipalign -f -p 4`）。
- **字体内嵌坑（已修，别改回去）**：`pstouch.rs` 里 `CJK_FONT` 必须保持 `static CJK_FONT: &[u8]`，若写回 `const` 会被 ThinLTO 复制两份 11MB 字体，APK 暴涨到 81MB。改成 `static` 后包体约 71.5–72MB。
- 推 GitHub 建议走 `https://api.github.com` 的 git blobs/trees/commits/refs API（沙箱直连 github.com 经常 502）。GitHub Token 之前已在聊天中明文发过，**请尽快 Revoke 旧 Token 并换新账号自己的 Token**。

## 2. 已完成的旧功能（0.53.32 ~ 0.53.38 摘要，勿回退）
- 组展开/折叠持久化：PSD `lsct` 与 PSDX `GroupTag.open`（serde default true）读写恢复 `collapsed_groups`；「完成→保存→图库重开全展开」根因是 `dismiss_all_children()` 里误调 `collapsed_groups.clear()`，已移到 `reset_doc_state()`。
- 0.53.34：图库复制 + 删除二次确认弹窗 `gallery_del_confirm_window`；变换锁定图层 `Transform.li`、`transform_lift_front`（按图层效果 / 显示在前面）。
- 0.53.35：浏览框与变换框统一用 `rasterize_layer_ext` + `compute_content_bbox_ext`，变换时隐藏浏览框并清 `browse_frame` 缓存。
- 0.53.36：`layer_panel` 里对可见行优先调 `pump_layer_thumbnails(ui.ctx(), &thumb_prio, 12)` 修缩略图空白。
- 0.53.37/38：组头单击延迟 260ms（`group_click_pending`）展开/折叠，双击或 260ms 内再点选中该组；图层与组长按 350ms 拖拽（`layer_drag: LayerDrag`、`group_drag: GroupDrag`），落位函数 `compute_drop_index` / `compute_drop_group_path` / `commit_layer_drag` / `commit_group_drag` / `op_sort_layer`。

## 3. 0.53.39 三项需求：改了什么、还差什么、怎么收尾

### 需求一：宽屏顶栏「合并」按钮 + 强制合并（代码已写完）
- `layer_panel_top_rects` 已改：宽屏返回 4 个 Rect 或调整后的布局（宽态 `[多选][合并][收回(拓宽)][✖]`，窄态保持 `[图层][拓宽][✖]`，窄态不画合并）。注意：函数签名/返回元组以当前代码为准（本次编辑把返回改为包含合并按钮矩形，相关旧测试已同步解包）。
- 组行右侧的「合并 / 并」小按钮与 `group_merge` 分支已删除，`body` 区域扩到整行宽。
- 顶栏「合并」按钮调智能合并入口（`merge_smart_target` 之类，搜索 `fn merge_` 查看）：优先处理双击选中的组 → 多选/勾选图层 → 当前层所在组（不在组内只 `say(...)` 轻提示）。
- `merge_indices_into_layer` 已改为**强制合并**：
  - 不再过滤 `layer_eff_visible`，隐藏像素层也一起合成；结果可见性取原组是否有效可见（全隐藏组保持隐藏），提示里注明“含 N 个隐藏图层”。
  - 只有 1 个像素层时不拒绝：移出该组并解散组（清掉对应 group_path / 让组自然消失），记录 `push_undo` 可一步撤销，只弹 `say` 轻提示。
  - 调整图层 `l.adjust.is_some()` 跳过并保留，提示带“跳过 N 个调整图层”。
  - `merge_group_layers` 同步改为强制合并整组、结果放外层 `outer` group_path，命名 `原名（合并）`。
- **收尾**：确认宽屏 4 按钮不重叠且点击命中正常；跑 `merge_group` 相关测试（旧测试 `merge_group_combines_visible_keeps_hidden_nested_and_undo` 已改写为“隐藏层也并入、像素不变、可撤销”，请验证通过）。

### 需求二：浏览工具下面板不自动收回 + 选中联动定位（代码已写，**有 1 个测试未过，优先修这里**）
- 目标：当前工具为「浏览」（`self.browse_mode == true`）且图层面板开着时：
  - 点画布、`上一层/下一层`（`browse_step_layer`）不收面板、不吞触摸。
  - 点中图层后：若所在组折叠 → **不展开组**，高亮该折叠组头（浅蓝底/亮青描边，含祖先链），并滚入视野；若组展开 → 选中图层若不在可视区则自动滚动露出，并保持选中高亮。
- 已改位置：
  - `dismiss_popups_on_outside_press`：`browse_mode` 下保留 `layer_panel_open`（不置 false、不 push `Popup::LayerPanel` 关闭、不拦截本次触摸）。
  - `modal_shields`：`browse_mode` 下不再铺 `shield_layer` 透明遮罩（搜 `shield_layer`，条件加了 `!(self.browse_mode && self.layer_panel_open)` 之类判断）。
  - `dismiss_modeless_popups`（约 11800 行附近）：浏览模式下保留 `layer_panel_open`（点「变换」等全屏手柄操作时仍会走退出浏览/关面板分支，属预期）。
  - `browse_pick_at` 命中图层后调用了定位函数（搜 `reveal_current_layer_in_panel` / `reveal_` 定位，名字以代码为准）；`browse_step_layer` 末尾也调用同一 reveal。
  - `layer_panel` 绘制：组头高亮条件除 `all_sel` 外，增加了 `current_layer` 属于该组（折叠时高亮祖先链）；消费 `pending_reveal_row` / 滚动目标字段（字段名搜 `reveal`，在 `PSTouchApp` 结构体与 `new()`、`reset_doc_state()` 中已同步声明/初始化）。
- **当前卡点**：测试 `browse_mode_canvas_tap_keeps_panel_open`（在 `mod group_visibility_tests` 内，文件末尾附近）失败：模拟点画布后断言 `app.layer_panel_open` 仍为 true 失败。排查方向：
  1. 测试里模拟点画布走的是完整帧 `run_full`/`tap` 还是 `layer_panel` 单测，检查触摸释放阶段是否走了 `Gesture::Browse` 结束分支里的关面板逻辑（`exit_browse_mode` 内会 `layer_panel_open = false`，搜索确认浏览态点选不该调 `exit_browse_mode`）。
  2. 检查 `raw_input_hook` 或 `ui` 末尾是否有别的 `if !over_panel { dismiss... }` 未加 `!self.browse_mode` 判断（用 `grep -n "layer_panel_open = false" apps/tracedraw/src/pstouch.rs` 逐个核对剩余关闭点）。
  3. 用 `cargo test -p tracedraw --lib browse_mode_canvas_tap_keeps_panel_open -- --nocapture` 看打印的 sp/vc/browse_mode 状态。
- 折叠组头高亮 + 自动滚入视野的测试 `browse_reveal_collapsed_group_head_and_expanded_layer`（同模块内）在上一轮单独跑 `group_visibility_tests` 时其余项已过，仅上面那 1 项在查。

### 需求三：拖拽改为「空位让位式 + 让位动画」（代码已写完，相关测试已过）
- 交互标准参照开源 `egui_dnd` 与 Android `ItemTouchHelper`：移除被拖块、在目标槽位留空位、其它行补位并做位置动画，松手落在空位处，**不再画蓝色插入线**。
- 当前实现位置（`layer_panel` 内）：
  - 构造 `order_map` / `slot_of_row`：按 `layer_drag`（`orig_pos` 与 `target_pos`）或 `group_drag`（`block_start..block_start+block_len` 与 `g.slot`）把原行映射到“移除被拖块 + 空位占位”后的新行位置；总行数保持不变（空位占 `block_len` 行，所以列表滚动范围不跳）。
  - 每行 y 坐标用 `ui.ctx().animate_value_with_time(egui::Id::new(("lp_row_y", key)), target_y, 0.15)` 做平滑补位（注意 `layer_list_scroll` 本身不随动画滞后，否则滚动会抖）。
  - 绘制阶段在空位区间画圆角浅底/虚线凹槽（`Color32::from_rgba_unmultiplied(...)` 槽位底色），不画 `(70,200,255)` 蓝线；顶部最后画跟随手指的悬浮圆角卡片（图层缩略图+名字 / `组：名字`）。
  - slot 计算仍在原拖拽状态机里（按 `current_y` 对除自身块外的行中线计数），松手直接调原 `commit_layer_drag(li, slot, n)` / `commit_group_drag(gid, slot)`，**预览空位和最终落点共用同一个 slot，保证所见即所得**。
  - 激活提示文案改为「已启用排序，拖到空位松手」「已选中组，拖到空位松手」。
- 旧测试 `armed_layer_drag_keeps_all_rows_unshifted_and_draws_floating_card_and_line` 已改写为空位让位断言；`group_drag_moves_whole_group_block_without_splitting` 也已适配新 slot，上一轮均已通过。

## 4. 接手后建议执行顺序（30 分钟收尾）
1. `git checkout handoff/0.53.39-wip`（或直接用 GitHub 网页/另一账号拉该分支），把根目录 `debug.keystore` 放到 `~/.android/debug.keystore`。
2. 跑 `cargo test -p tracedraw --lib group_visibility_tests -- --test-threads=1` 和 `cargo test -p tracedraw --lib layer_reorder_tests -- --test-threads=1`。
3. 修 `browse_mode_canvas_tap_keeps_panel_open`（按 3.需求二 的 3 个排查点查 `layer_panel_open = false` 残留分支）。注意 `pstouch` 全量测试一起跑有全局 `doc_w/doc_h` 并发串扰和个别基线失败（`outside_canvas_tests`、单个 `nudge_big_buttons_tests` 单独跑就失败，属历史遗留），按模块分开跑即可。
4. 打 0.53.39 测试包验证真机手感：①宽屏合并含隐藏层组、双击组高亮组头；②浏览模式开面板点画布/上一层下一层不收面板且折叠组头亮起；③长按图层和组看空位让位动画与落点一致。

## 5. 接手收尾记录（0.53.39 完成）
- 工作台已同步到 `handoff/0.53.39-wip`（`3f691df`），旧 `_Test` 仓库 main（`de788fb`）保留在本地 `main` 分支与远端 `origin` 备份，新远端以 `mainrepo` 指向 `PS_Touch_Android`。
- `browse_mode_canvas_tap_keeps_panel_open` 失败根因：`dismiss_popups_on_outside_press` 中虽已计算 `keep_layer_panel` 与 `closed_layer_panel`，但下一行仍无条件执行 `self.layer_panel_open = false`，把浏览模式下点画布/点底栏「下层」时的面板保留逻辑抵消（且因此 `closed_layer_panel=false`，`popup_outside_dismissed` 为空）。
- 修复：仅将该行改为 `if !keep_layer_panel { self.layer_panel_open = false; }`；保留 `dismiss_modeless_popups` 原语义，确保浏览模式下底栏「图层」按钮与面板右上 `✕` 仍可手动关闭面板。
- 测试（`--test-threads=1` 按模块跑）全绿：`group_visibility_tests` 22/22、`layer_reorder_tests` 1/1、`merge` 42/42、`popup_dismiss_tests` 5/5、`popup_exclusive_tests` 3/3、`narrow_bottom_bar_regress_tests` 32/32（含 `merge_group_force_includes_hidden_dissolves_group_and_undo`）、`outside_canvas_tests` 12/12、`browse_as_real_tool_tests` 2/2、`browse_tool_and_quick_preview_tests` 2/2。
- 打包签名：使用本仓库根目录 `debug.keystore`（已同步至 `~/.android/debug.keystore`，原 keystore 已备份），SHA-256 指纹 `8F:06:1A:83:A0:85:38:EB:FB:A2:D9:A9:26:11:A2:98:6A:5D:A7:4D:BB:A5:B6:57:CB:AA:22:4D:56:86:6E:58`。未推送 GitHub main，未改线上 Release。
