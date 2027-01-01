// 三个发现入口从同一份操作清单生成。实际执行时各处理器仍逐项复核资源和权限。
use super::*;

pub(super) fn can_upload(k: &AccessKey) -> bool {
    match k.grant {
        Grant::Managed { .. } => k.permits(Permission::Upload),
        _ => k.can_run,
    }
}

fn object(fields: Value, required: &[&str]) -> Value {
    let mut schema = json!({"type":"object","properties":fields,"additionalProperties":false});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

// 为 Agent 区分投递、NAS 运行与清理回执，明确空值和时间单位。
fn result_schema(id: &str, managed: bool) -> Value {
    let reference = |name: &str| json!({"$ref":format!("#/components/schemas/{name}")});
    let items = |name: &str| json!({"type":"object","properties":{"items":{"type":"array","items":reference(name)}}});
    match id {
        "managedDevices" => items("Device"),
        "capacity" if managed => items("Device"),
        "managedDevice" => reference("Device"),
        "folders" => items("Folder"),
        "folderStatus" => reference("Folder"),
        "folderHistory" => items("Report"),
        "createFolder" | "updateFolder" => json!({"type":"object","properties":{
            "id":{"type":"string"},"ok":{"type":"boolean"},
            "requires_install":{"type":"boolean","description":"本次新增转存授权，需要在电脑安装新脚本"}}}),
        "requestPush" => json!({"type":"object","properties":{"ok":{"type":"boolean"},
            "push_state":{"type":"string","enum":["requested"]}}}),
        "tasks" => items("Task"),
        "task" | "createTask" | "upsertTask" | "registerDevice" => reference("Task"),
        "runTask" | "runStatus" => reference("Run"),
        "capabilities" => json!({"type":"object","properties":{"grant":{"type":"object"},
            "task_ids":{"type":"array","items":{"type":"integer"}},"can_run":{"type":"boolean"},
            "operations":{"type":"array","items":{"type":"object","properties":{
                "method":{"type":"string"},"path":{"type":"string"},"operation":{"type":"string"}}}},
            "rules":{"type":"array","items":{"type":"string"}}}}),
        _ => json!({"type":"object"}),
    }
}

fn schemas() -> Value {
    let text = json!({"type":"string"});
    let number = json!({"type":"integer","format":"int64"});
    let count = json!({"type":"integer","format":"int64","nullable":true,"description":"null 表示暂无上报"});
    let timestamp =
        json!({"type":"integer","format":"int64","nullable":true,"description":"Unix 秒"});
    let flag = json!({"type":"boolean"});
    let mut schemas = json!({});
    schemas["Device"] = json!({"type":"object","properties":{
        "id":number,"name":text,"label":text,"platform":text,"online":flag,"enabled":flag,
        "paired":flag,"last_seen":timestamp,"schedule":text,"default_schedule":text,
        "awaiting_first_poll":{"type":"boolean","description":"当前密钥尚未首次报到。换钥保留上次真实心跳，online 仍按最近 15 分钟计算"},
        "smb_share":{"type":"string","nullable":true,"description":"仅限有 pair 权限的 Windows 设备，NAS 配置的完整 SMB 中转根"},
        "plan":{"type":"object","properties":{"id":number,"enabled":flag,"schedule":{"type":"string","nullable":true}}},
        "folders":{"type":"array","items":{"$ref":"#/components/schemas/Folder"}}}});
    schemas["Folder"] = json!({"type":"object","properties":{
        "id":text,"label":text,"source":text,"transfer":flag,"enabled":flag,"schedule":text,
        "effective_schedule":text,"exclude":{"type":"array","items":text},
        "push_state":{"type":"string","enum":["paused","unpaired","requested","waiting","reported","failed"]},
        "last_report":timestamp,"local_bytes":count,"local_files":count,"cloud_bytes":number,
        "cloud_prefix":text,"requires_transfer_authorization":{"type":"boolean","description":"尚未收到转存上报，请核对电脑授权与脚本安装情况"}}});
    schemas["Report"] = json!({"type":"object","properties":{"at":text,"ok":flag,
        "bytes":number,"files":number,"sent":count,"sent_bytes":count,
        "removed":{"type":"integer","nullable":true,"description":"本轮已删除设备原件数，null 表示未知"}}});
    schemas["Task"] = json!({"type":"object","properties":{"id":number,"name":text,"type":text,
        "schedule":{"type":"string","nullable":true},"enabled":flag,"active":flag,
        "remote_dir":text,"last_run":{"type":"object","nullable":true}}});
    schemas["Run"] = json!({"type":"object","properties":{"run_id":text,"id":number,"task_id":number,
        "status":text,"started_at":timestamp,"finished_at":timestamp,"uploaded":count,
        "uploaded_bytes":count,"failed":count}});
    schemas
}

fn paths(k: &AccessKey) -> Value {
    let managed = matches!(k.grant, Grant::Managed { .. });
    let mut paths = json!({});
    let mut add = |method: &str, path: &str, id: &str, summary: &str, body: Option<Value>| {
        let mut params = Vec::new();
        for part in path.split('/').filter(|s| s.starts_with('{')) {
            let name = part.trim_matches(['{', '}']);
            let ty = if name == "id" && !(method == "put" && path == "/tasks/{id}") {
                "integer"
            } else {
                "string"
            };
            params.push(json!({"in":"path","name":name,"required":true,"schema":{"type":ty}}));
        }
        let mut op = json!({"operationId":id,"summary":summary,"parameters":params,
            "responses":{"200":{"description":"操作成功","content":{"application/json":{"schema":result_schema(id,managed)}}},
            "default":{"description":"查看 HTTP 状态码及错误说明"}}});
        if let Some(schema) = body {
            op["requestBody"] =
                json!({"required":true,"content":{"application/json":{"schema":schema}}});
        }
        paths[path][method] = op;
    };
    add("get", "/status", "status", "检查连接和接口版本", None);
    add(
        "get",
        "/capabilities",
        "capabilities",
        "查询当前授权、资源编号和允许的操作",
        None,
    );
    add(
        "get",
        "/openapi.json",
        "openapi",
        "获取当前密钥对应的 OpenAPI 文档",
        None,
    );
    add("get", "/docs", "docs", "读取接入说明和操作限制", None);
    add(
        "get",
        "/capacity",
        "capacity",
        "查询授权范围内的容量统计",
        None,
    );
    if !managed || k.permits(Permission::Upload) {
        add("get", "/tasks", "tasks", "列出授权任务与最近运行摘要", None);
        add("get", "/tasks/{id}", "task", "按数字任务编号查询状态", None);
        add(
            "get",
            "/runs/{run_id}",
            "runStatus",
            "按运行标识查询入队或执行结果",
            None,
        );
        if can_upload(k) {
            add(
                "post",
                "/tasks/{id}/run",
                "runTask",
                "触发整个任务，返回 run_id。共享 NAS 计划涉及全部设备",
                None,
            );
        }
    }
    let string = json!({"type":"string"});
    if matches!(k.grant, Grant::Device { .. } | Grant::Local { .. }) {
        let local = matches!(k.grant, Grant::Local { .. });
        let mut fields = json!({"name":string,"device":string,"external_id":string});
        if k.can_run {
            fields["schedule"] =
                json!({"type":"string","description":"NAS 五段 cron，省略表示仅手动"});
        }
        if local {
            fields["type"] = json!({"type":"string","enum":["mirror","archive"]});
            fields["source"] = string.clone();
            fields["keep"] = json!({"type":"integer","description":"仅用于归档"});
        } else {
            fields["type"] = json!({"type":"string","enum":["inbound"]});
            add(
                "post",
                "/devices",
                "registerDevice",
                "注册专属入站计划，device 须与授权设备名相同",
                Some(object(fields.clone(), &["name"])),
            );
            add(
                "post",
                "/devices/{id}/plan",
                "fixedPlan",
                "生成固定推送脚本，id 为入站任务编号",
                Some(object(
                    json!({
                        "device":string,"mount":string,"sources":{"type":"array","items":string,"minItems":1},
                        "platform":{"type":"string","enum":["windows","linux","macos"]},"minutes":{"type":"integer","enum":[15,30,60,120]}
                    }),
                    &["device", "sources"],
                )),
            );
            add(
                "put",
                "/devices/{id}/receipt",
                "receipt",
                "设置独立回执令牌，传 null 撤销",
                Some(object(
                    json!({
                        "device":string,"token":{"type":"string","nullable":true,"writeOnly":true,"pattern":"^[a-fA-F0-9]{64}$"}
                    }),
                    &["device", "token"],
                )),
            );
        }
        let registration = object(
            fields,
            if local {
                &["name", "source"]
            } else {
                &["name", "type"]
            },
        );
        add(
            "post",
            "/tasks",
            "createTask",
            "注册授权范围内的任务",
            Some(registration.clone()),
        );
        add(
            "put",
            "/tasks/{id}",
            "upsertTask",
            "按字符串 external_id 创建或完整更新任务",
            Some(registration),
        );
        if k.can_run {
            add(
                "post",
                "/tasks/{id}/enable",
                "enableTask",
                "启用本密钥注册的任务",
                None,
            );
            add(
                "post",
                "/tasks/{id}/disable",
                "disableTask",
                "暂停本密钥注册的任务",
                None,
            );
        }
    }
    if managed {
        add(
            "get",
            "/managed-devices",
            "managedDevices",
            "列出已授权设备、目录、容量与 NAS 计划",
            None,
        );
        add(
            "get",
            "/managed-devices/{id}",
            "managedDevice",
            "按受管设备编号查询设备详情",
            None,
        );
        let base = "/managed-devices/{id}/folders";
        let item = "/managed-devices/{id}/folders/{fid}";
        add("get", base, "folders", "列出设备目录及生效周期", None);
        add(
            "get",
            &format!("{item}/status"),
            "folderStatus",
            "读取推送状态、本地容量和云端索引容量",
            None,
        );
        if k.permits(Permission::History) {
            add(
                "get",
                &format!("{item}/history"),
                "folderHistory",
                "最近 20 次设备上报，removed 为已清理的设备原件数",
                None,
            );
        }
        let write = k.permits(Permission::Backup) || k.permits(Permission::Transfer);
        let mut fields = json!({});
        if k.permits(Permission::Schedule) {
            fields["schedule"] = json!({"type":"string","description":"五段 cron，manual 仅手动，空字符串继承设备周期"});
            for (op, id, label) in [
                ("enable", "enableFolder", "启用目录"),
                ("disable", "disableFolder", "暂停目录并取消待领取请求"),
            ] {
                add("post", &format!("{item}/{op}"), id, label, None);
            }
        }
        if write {
            let modes: Vec<bool> = [false, true]
                .into_iter()
                .filter(|t| {
                    k.permits(if *t {
                        Permission::Transfer
                    } else {
                        Permission::Backup
                    })
                })
                .collect();
            fields["label"] = string.clone();
            fields["source"] =
                json!({"type":"string","description":"设备绝对路径，已有目录不可换路径"});
            fields["transfer"] = json!({"type":"boolean","enum":modes,"description":"true 表示云端转存，设备核对后永久删除原件。首次开启需安装新脚本"});
            fields["exclude"] = json!({"type":"array","items":string,"maxItems":32,"description":"精确文件名或目录名"});
            add(
                "post",
                base,
                "createFolder",
                "新增目录，默认增量备份、仅手动，返回 id 和 requires_install",
                Some(object(
                    fields.clone(),
                    if k.permits(Permission::Backup) {
                        &["label", "source"]
                    } else {
                        &["label", "source", "transfer"]
                    },
                )),
            );
        }
        if write || k.permits(Permission::Schedule) {
            add(
                "put",
                item,
                "updateFolder",
                "按字段更新目录，未传字段保留，切换类型需要两种写权限",
                Some(object(fields, &[])),
            );
        }
        if k.permits(Permission::Remove) {
            add(
                "delete",
                item,
                "removeFolder",
                "移除目录管理，保留设备文件、已投递文件与云端数据",
                None,
            );
        }
        if k.can_run {
            add(
                "post",
                &format!("{item}/run"),
                "requestPush",
                "请求设备下次轮询时推送，不能直接执行文件删除",
                None,
            );
        }
    }
    paths
}

pub(super) async fn spec(Extension(k): Extension<AccessKey>) -> Json<Value> {
    Json(
        json!({"openapi":"3.0.3","info":{"title":"QuantumArk 开放 API","version":env!("CARGO_PKG_VERSION")},
        "servers":[{"url":"/api/v1"}],"security":[{"bearerAuth":[]}],
        "components":{"schemas":schemas(),"securitySchemes":{"bearerAuth":{"type":"http","scheme":"bearer"}}},
        "paths":paths(&k)}),
    )
}

pub(super) async fn capabilities(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
) -> Reply {
    let mut operations = Vec::new();
    for (path, methods) in paths(&k).as_object().unwrap() {
        for (method, op) in methods.as_object().unwrap() {
            operations.push(
                json!({"method":method.to_uppercase(),"path":path,"operation":op["operationId"]}),
            );
        }
    }
    let tasks: Vec<_> = visible(&s, &k)?.into_keys().collect();
    Ok(Json(
        json!({"version":env!("CARGO_PKG_VERSION"),"grant":k.grant,"can_run":k.can_run,
        "task_ids":tasks,"operations":operations,"docs":"/api/v1/docs","openapi":"/api/v1/openapi.json",
        "limits":{"body_bytes":32768,"history":20},"rules":rules()}),
    ))
}

fn rules() -> Value {
    json!([
        "受管设备 id、目录 fid 和 NAS 任务 id 不同。目录默认仅手动，可设五段 cron，空字符串继承设备周期。",
        "操作转存目录还须 transfer 权限。切换类型须同时允许 backup 和 transfer。转存按批次保存，清空后仍会按周期扫描。",
        "requires_install 表示新增转存授权须在设备端重新安装脚本。所有目录均受本机授权范围限制。",
        "requested 表示等待电脑领取，reported 表示设备已上报。两者均不能证明已上传到云端。removed 仅统计已删除设备原件。",
        "受管密钥的 can_run 允许请求电脑推送。upload 另行授权整个 NAS 计划及其汇总运行记录，可能涉及其他设备。",
        "任务入队后用 run_id 查询。目录历史只保留最近 20 次，不能据此推算完整月度统计。"
    ])
}

pub(super) async fn docs(Extension(k): Extension<AccessKey>) -> Json<Value> {
    Json(
        json!({"base":"/api/v1","auth":"使用下载配置中的 Bearer 密钥，仅限本机或局域网，跨设备建议 HTTPS。",
        "discovery":["/capabilities","/openapi.json"],"rules":rules(),"paths":paths(&k),"components":{"schemas":schemas()},
        "errors":{"400":"参数错误","401":"密钥无效或已撤销","403":"来源或权限不符","404":"资源不存在或未授权","409":"状态冲突","413":"请求体过大","422":"JSON 字段错误","429":"风控冷却中"}}),
    )
}
