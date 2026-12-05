use rusqlite::{Transaction, named_params};
use serde_json::{Value, json};

pub(super) fn apply(tx: &Transaction<'_>) -> Result<(), Box<dyn std::error::Error>> {
    let [
        version,
        index,
        command_type,
        events,
        insert_event,
        projects,
        create_project,
        delete_project,
        receipts,
    ] = include!("../../data/schema/queries_55.rs");
    for ddl in [version, index, command_type] {
        tx.execute_batch(ddl)?;
    }
    let mut read = tx.prepare(events)?;
    let mut insert = tx.prepare(insert_event)?;
    let mut rows = read.query([])?;
    while let Some(row) = rows.next()? {
        let mut metadata = json!({"applicationEventVersion":2});
        for (offset, field) in [
            "runId",
            "nodeId",
            "driver",
            "providerInstanceId",
            "rawEventId",
        ]
        .iter()
        .enumerate()
        {
            if let Some(value) = row.get::<_, Option<String>>(3 + offset)? {
                metadata[field] = Value::String(value);
            }
        }
        let actor = if metadata.get("rawEventId").is_none() {
            "server"
        } else {
            "provider"
        };
        insert.execute(named_params!{
            ":event_event_id":row.get::<_,String>(0)?,":event_command_id":row.get::<_,Option<String>>(1)?,
            ":event_thread_id":row.get::<_,String>(2)?,":event_event_type":row.get::<_,String>(8)?,
            ":event_occurred_at":row.get::<_,String>(9)?,":event_payload_json":row.get::<_,String>(10)?,
            ":actorKind":actor,":metadata":serde_json::to_string(&metadata)?
        })?;
    }
    let metadata = r#"{"applicationEventVersion":2,"migration":39}"#;
    let mut read = tx.prepare(projects)?;
    let mut rows = read.query([])?;
    let mut create = tx.prepare(create_project)?;
    let mut delete = tx.prepare(delete_project)?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let updated: String = row.get(6)?;
        let created_id = format!("migration:39:project:{id}:baseline");
        let model: Option<String> = row.get(3)?;
        let payload = json!({
            "projectId":id,"title":row.get::<_,String>(1)?,"workspaceRoot":row.get::<_,String>(2)?,
            "defaultModelSelection":model.as_deref().map(serde_json::from_str::<Value>).transpose()?,
            "scripts":serde_json::from_str::<Value>(&row.get::<_,String>(4)?)?,
            "createdAt":row.get::<_,String>(5)?,"updatedAt":updated
        });
        create.execute(named_params!{":createdEventId":created_id,":project_project_id":id,
            ":project_updated_at":updated,":createdPayloadJson":serde_json::to_string(&payload)?,":migrationMetadataJson":metadata})?;
        if let Some(deleted) = row.get::<_, Option<String>>(7)? {
            let payload = json!({"projectId":id,"deletedAt":deleted});
            delete.execute(named_params!{":deletedEventId":format!("migration:39:project:{id}:deleted"),
                ":project_project_id":id,":project_deleted_at":deleted,":createdEventId":created_id,
                ":deletedPayloadJson":serde_json::to_string(&payload)?,":migrationMetadataJson":metadata})?;
        }
    }
    tx.execute_batch(receipts)?;
    Ok(())
}
