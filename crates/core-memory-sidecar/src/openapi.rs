//! The OpenAPI 3.1 document for `core-memory serve`.
//!
//! Schemas come from the same schemars derives that publish the contracts,
//! so the API description cannot drift from the types the server uses.

use schemars::generate::SchemaSettings;
use serde_json::{Value, json};

use core_memory_contract::{
    AdmissionOutcome, MatchAnswer, MatchRequest, RecallAnswer, RecallRequest, SearchAnswer,
    SearchRequest, SelectAnswer, SelectRequest, SourceEvent,
};
use core_memory_core::SELECT_GUIDE;

use crate::server::{
    BatchRequest, BatchResponse, CheckpointResponse, ErrorResponse, ReadyResponse,
};

pub fn document() -> Value {
    let mut generator = SchemaSettings::draft2020_12()
        .with(|s| s.definitions_path = "#/components/schemas/".into())
        .into_generator();
    let source_event = generator.subschema_for::<SourceEvent>();
    let outcome = generator.subschema_for::<AdmissionOutcome>();
    let batch_request = generator.subschema_for::<BatchRequest>();
    let batch_response = generator.subschema_for::<BatchResponse>();
    let checkpoint = generator.subschema_for::<CheckpointResponse>();
    let ready = generator.subschema_for::<ReadyResponse>();
    let error = generator.subschema_for::<ErrorResponse>();
    let recall_request = generator.subschema_for::<RecallRequest>();
    let recall_answer = generator.subschema_for::<RecallAnswer>();
    let search_request = generator.subschema_for::<SearchRequest>();
    let search_answer = generator.subschema_for::<SearchAnswer>();
    let select_request = generator.subschema_for::<SelectRequest>();
    let select_answer = generator.subschema_for::<SelectAnswer>();
    let match_request = generator.subschema_for::<MatchRequest>();
    let match_answer = generator.subschema_for::<MatchAnswer>();
    let schemas = generator.take_definitions(true);

    let json_body = |schema: &schemars::Schema| json!({"application/json": {"schema": schema}});
    let outcome_response =
        |description: &str| json!({"description": description, "content": json_body(&outcome)});
    let error_response =
        |description: &str| json!({"description": description, "content": json_body(&error)});
    // A status that carries an outcome in one case and an error in another.
    let outcome_or_error = |description: &str| {
        json!({
            "description": description,
            "content": {"application/json": {"schema": {"oneOf": [&outcome, &error]}}},
        })
    };

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Core Memory engine",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Admit SourceEvents and receive typed admission outcomes. An accepted event is stored in PostgreSQL before the answer is sent. Recall what is stored: the text that holds some words, verbatim, with what a judge said of how it relates.",
        },
        "paths": {
            "/v1/events": {
                "post": {
                    "operationId": "admitEvent",
                    "summary": "Admit one SourceEvent",
                    "security": [{"bearer": []}],
                    "requestBody": {"required": true, "content": json_body(&source_event)},
                    "responses": {
                        "200": outcome_response("Accepted, or a replay of an event already admitted"),
                        "400": outcome_or_error("Refused as malformed. Or, as an error, the request body could not be read"),
                        "401": error_response("Missing or unknown bearer token. Answered before any of the body is read"),
                        "403": outcome_response("Refused: the token holds no grant for the scope, or the scope is not enrolled, paused or revoked"),
                        "408": error_response("The request body did not arrive in time"),
                        "409": outcome_response("Identity conflict: the key was admitted with different content. Or checkpoint conflict: the event's checkpoint does not follow the stored one"),
                        "410": outcome_response("Refused: the event was erased"),
                        "413": outcome_or_error("Refused as oversize: the content or the metadata is over its limit. Or, as an error, the request body is over the server's limit"),
                        "422": outcome_response("Refused: the profile does not exist or cannot admit the event"),
                        "503": {
                            "description": "Busy: the store cannot take the event right now, because it is unreachable, overloaded or being upgraded. Retry after the given delay. Not a terminal failure.",
                            "headers": {"Retry-After": {"schema": {"type": "integer"}, "description": "Seconds"}},
                            "content": json_body(&outcome),
                        },
                    },
                },
            },
            "/v1/events/batch": {
                "post": {
                    "operationId": "admitEvents",
                    "summary": "Admit several SourceEvents in order; one outcome per event",
                    "security": [{"bearer": []}],
                    "requestBody": {"required": true, "content": json_body(&batch_request)},
                    "responses": {
                        "200": {"description": "One outcome per event, in request order. Read every outcome: some events may be busy or refused while others were accepted.", "content": json_body(&batch_response)},
                        "400": error_response("The body is not {\"events\": [...]}"),
                        "401": error_response("Missing or unknown bearer token. Answered before any of the body is read"),
                        "408": error_response("The request body did not arrive in time"),
                        "413": error_response("Too many events in one batch, or the request body is over the server's limit"),
                        "503": {
                            "description": "Every event is busy: the store took none of them. Retry the batch after the given delay.",
                            "headers": {"Retry-After": {"schema": {"type": "integer"}, "description": "Seconds"}},
                            "content": json_body(&batch_response),
                        },
                    },
                },
            },
            "/v1/checkpoints": {
                "get": {
                    "operationId": "readCheckpoint",
                    "summary": "A reader's stored position, to resume from after a restart",
                    "security": [{"bearer": []}],
                    "parameters": [
                        {"name": "scope", "in": "query", "required": true, "schema": {"type": "string"}},
                        {"name": "key", "in": "query", "required": true, "schema": {"type": "string"}},
                    ],
                    "responses": {
                        "200": {"description": "The stored sequence and hash", "content": json_body(&checkpoint)},
                        "400": error_response("`scope` or `key` is missing or is not a name"),
                        "401": error_response("Missing or unknown bearer token"),
                        "403": error_response("The token holds no grant for the scope"),
                        "404": error_response("No checkpoint is stored under the key"),
                        "503": {
                            "description": "The store cannot answer right now. Retry after the given delay",
                            "headers": {"Retry-After": {"schema": {"type": "integer"}, "description": "Seconds"}},
                            "content": json_body(&error),
                        },
                    },
                },
            },
            "/v1/recall": {
                "post": {
                    "operationId": "recall",
                    "summary": "The stored text that holds some words or answers a question, with what a judge said of how it relates",
                    "description": "Searches the scopes the token may recall from, or those of them the request names. A chunk that holds any word of the query matches, and those that hold more of the words, or rarer ones, come first; `match` set to `all` requires every word. A match a judge read as replaced or withdrawn is returned where it ranks, marked `current: false` with `ended_by` and `ended_with`, and the statement the judge said now stands follows it as its `successor` and takes no place of `limit`: what a judge said is a reading to weigh against the text. A match whose source sent a later version of it gives its place to the version in force, unless `include_ended` is set. Arrows are followed up to `follow` steps, never into a scope the request may not read. Text comes verbatim, chunk by chunk, up to 1 MiB in one answer. With `max_chars` whole beads are left out until the answer, as it is sent, takes at most that many characters, and `left_out` counts them; an answer sent as text takes at most 20,000 unless it says otherwise. The answer is JSON unless the request's `Accept` names `text/plain` first: then it is plain text for a reader, the same statements word for word with who said each, when and whether it stands, and how a judge related them, without IDs. Pausing or revoking a scope does not stop it being recalled; erasing a message does. Where the engine has an embedder, the query is also searched for by meaning: it is sent to the embedder to be given a vector, unless `search` is `words`, and the answer's `meaning` says whether it was and each match's `by` says which search found it. With `sources`, only what those sources sent is searched, and with `except_sources`, everything but what those sent, as if the store held nothing else; a source is named by an event's `source_ns`, whole, and a name no event carries matches nothing. Either confines the search alone: arrows are followed to what any source sent, and what follows a match or stands in its place is returned whichever source sent it.",
                    "security": [{"bearer": []}],
                    "requestBody": {"required": true, "content": json_body(&recall_request)},
                    "responses": {
                        "200": {"description": "What was found: `matched`, `no_match`, `no_terms` when the query holds no word to look for (only common words, punctuation or words to leave out), or `not_searched` when no search could be made: the one by meaning that was asked for alone, or any, because each ran past the time one search may take. `words` and `meaning` say why", "content": {"application/json": {"schema": &recall_answer}, "text/plain": {"schema": {"type": "string"}}}},
                        "400": error_response("The body is not a recall request, or a value is out of range: empty_query, query_too_long, query_control_character, bad_limit, bad_follow, bad_max_chars, bad_scopes or bad_sources"),
                        "401": error_response("Missing or unknown bearer token. Answered before any of the body is read"),
                        "403": error_response("The token may not recall from a scope the request names (scope_not_granted), or from any scope (recall_not_granted)"),
                        "408": error_response("The request body did not arrive in time"),
                        "413": error_response("The request body is over the server's limit"),
                        "503": {
                            "description": "The store cannot answer right now. Retry after the given delay",
                            "headers": {"Retry-After": {"schema": {"type": "integer"}, "description": "Seconds"}},
                            "content": json_body(&error),
                        },
                    },
                },
            },
            "/v1/search": {
                "post": {
                    "operationId": "search",
                    "summary": "The beads that match some words or a question, as IDs, up to 2000 deep",
                    "description": "The search a recall makes, read deeper and answered with IDs alone, for a caller that reads the store itself and joins the matches to the engine's tables in a query of its own. It searches the scopes the token may recall from, or those of them the request names. A chunk that holds any word of the query matches, and those that hold more of the words, or rarer ones, come first; `match` set to `all` requires every word. No arrow is followed, no text is returned, and a match that is no longer current is returned as any other. `matched` says how many beads hold a word in all. Where the engine has an embedder, the query is also searched for by meaning, unless `search` is `words`. With `chunks`, only the chunks named are searched, counted and weighed, as if the store held no others; a chunk the token may not search, or that does not exist, is left out without saying so. With `sources` or `except_sources`, only what the sources named sent, or everything but that, is searched, counted and weighed; with `chunks` too, a chunk is searched when it is named and its source is searched.",
                    "security": [{"bearer": []}],
                    "requestBody": {"required": true, "content": json_body(&search_request)},
                    "responses": {
                        "200": {"description": "What was found: `matched`, `no_match`, `no_terms` when the query holds no word to look for, or `not_searched` when no search could be made. `words` and `meaning` say why", "content": json_body(&search_answer)},
                        "400": error_response("The body is not a search request, or a value is out of range: empty_query, query_too_long, query_control_character, bad_depth, bad_scopes, bad_chunks or bad_sources"),
                        "401": error_response("Missing or unknown bearer token. Answered before any of the body is read"),
                        "403": error_response("The token may not recall from a scope the request names (scope_not_granted), or from any scope (recall_not_granted)"),
                        "408": error_response("The request body did not arrive in time"),
                        "413": error_response("The request body is over the server's limit"),
                        "503": {
                            "description": "The store cannot answer right now. Retry after the given delay",
                            "headers": {"Retry-After": {"schema": {"type": "integer"}, "description": "Seconds"}},
                            "content": json_body(&error),
                        },
                    },
                },
            },
            "/v1/select": {
                "post": {
                    "operationId": "select",
                    "summary": "The rows of one SELECT of the caller's own over the stored statements, how they relate and what a search finds",
                    "description": format!("For what a recall's words cannot ask: lists, counts, spans of time, joins. The query reads the scopes the token may recall from, or those of them the request names, and nothing else; it can change nothing of what is stored. It is read here and written again before it runs, so a table, a function or a clause that is not known is refused, with what to write instead. Text comes verbatim. At most 1,000 rows are given, and rows are left out from the end until the answer, as it is sent, takes at most `max_chars` characters, 20,000 unless the request says otherwise; `left_out` counts them. The answer is JSON unless the request's `Accept` names `text/plain` first. Each `memory_search` is made as `/v1/search` makes one, and sends its words to an embedder on the same terms. Each `sem_match` is asked as `/v1/match` asks a question, of the statements the rest of its `WHERE` leaves, or in the `SELECT` list of all the `WHERE` leaves. Each `sem_extract` is asked of the same, on the same terms, and gives the words of a statement that answer its question, never words of a model's own.\n\n```\n{SELECT_GUIDE}\n```"),
                    "security": [{"bearer": []}],
                    "requestBody": {"required": true, "content": json_body(&select_request)},
                    "responses": {
                        "200": {"description": "The rows, in the query's order, as arrays in the order of `columns`. `searches` says what each search of the query found, or that it could not look. `matches` says what a model answered to each `sem_match` of the query, `extracts` in how many statements it found words for each `sem_extract`, and both how many statements it did not read", "content": {"application/json": {"schema": &select_answer}, "text/plain": {"schema": {"type": "string"}}}},
                        "400": error_response("The body is not a select request, or the query is at fault, and `message` says what to write instead: empty_sql, sql_too_long, sql_control_character, sql_not_read, not_admitted, unknown_table, unknown_function, bad_search, too_many_searches, bad_match, bad_extract, bad_question, too_many_questions, too_many_statements (a question would be asked of more statements than it may be), match_nothing_to_read, match_refused (no statement a question was asked of was read), empty_query, query_too_long, sql_refused (by the database), too_slow, bad_max_chars, max_chars_too_small (the answer is longer than that without any row) or bad_scopes"),
                        "401": error_response("Missing or unknown bearer token. Answered before any of the body is read"),
                        "403": error_response("The token may not recall from a scope the request names (scope_not_granted), or from any scope (recall_not_granted)"),
                        "408": error_response("The request body did not arrive in time"),
                        "413": error_response("The request body is over the server's limit"),
                        "409": error_response("The request is not at fault, and making it again at once would change nothing: no model is set up for sem_match and sem_extract (no_matcher), no scope allows it the text (match_not_allowed), its budget for the day is spent (match_over_budget), or its binding has to be mended (match_misconfigured)"),
                        "503": {
                            "description": "The store cannot answer right now, the engine could not read the query now (not_read_now), or a model read no statement it was asked of (match_unavailable). Retry after the given delay",
                            "headers": {"Retry-After": {"schema": {"type": "integer"}, "description": "Seconds"}},
                            "content": json_body(&error),
                        },
                    },
                },
            },
            "/v1/match": {
                "post": {
                    "operationId": "match",
                    "summary": "What a model answers to one yes-or-no question of each of the statements named",
                    "description": "For a caller that has narrowed what it looks for to some statements, by a search or by a query of its own, and needs to know which of them answer a question no word or column would find. A model reads each statement as it is stored and answers `yes`, `no` or `unsure` of it alone. The answers pick statements for this caller: they are no facts about them, and nothing else the engine says of a statement is taken from them. A statement with no answer has `unread`, which says why, and is never a no. Only statements of the scopes the token may recall from are read, and only those whose scope allows the model's destination; every call has a receipt and counts against the binding's budget for the day. The same question asked again of the same statement gets the answer it had, at no cost, and asking again asks only about those with none. Off unless the engine has a `[matcher]`.",
                    "security": [{"bearer": []}],
                    "requestBody": {"required": true, "content": json_body(&match_request)},
                    "responses": {
                        "200": {"description": "Each statement's answer, in the order they were named, and what asking came to in `tally`", "content": json_body(&match_answer)},
                        "400": error_response("The body is not a match request, or a value is out of range: bad_question, bad_statements, too_many_statements or bad_scopes"),
                        "401": error_response("Missing or unknown bearer token. Answered before any of the body is read"),
                        "403": error_response("The token may not recall from a scope the request names (scope_not_granted), or from any scope (recall_not_granted)"),
                        "408": error_response("The request body did not arrive in time"),
                        "409": error_response("No model is set up to answer (no_matcher)"),
                        "413": error_response("The request body is over the server's limit"),
                        "503": {
                            "description": "The store cannot answer right now. Retry after the given delay",
                            "headers": {"Retry-After": {"schema": {"type": "integer"}, "description": "Seconds"}},
                            "content": json_body(&error),
                        },
                    },
                },
            },
            "/v1/ready": {
                "get": {
                    "operationId": "readiness",
                    "summary": "Whether new events would be admitted now",
                    "responses": {
                        "200": {"description": "Ready", "content": json_body(&ready)},
                        "503": {"description": "Not ready: the store is unreachable, takes no writes, refuses the engine's connection, or is at another schema version", "content": json_body(&ready)},
                    },
                },
            },
            "/v1/health": {
                "get": {
                    "operationId": "health",
                    "summary": "Liveness",
                    "responses": {"200": {"description": "The process is up"}},
                },
            },
            "/v1/schemas/{name}": {
                "get": {
                    "operationId": "contractSchema",
                    "summary": "A published contract's JSON Schema",
                    "parameters": [{
                        "name": "name", "in": "path", "required": true,
                        "schema": {"type": "string", "enum": ["source_event", "admission_outcome", "record"]},
                    }],
                    "responses": {
                        "200": {"description": "The JSON Schema"},
                        "404": error_response("No such contract"),
                    },
                },
            },
        },
        "components": {
            "schemas": schemas,
            "securitySchemes": {"bearer": {"type": "http", "scheme": "bearer"}},
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    if k == "$ref" {
                        if let Some(s) = v.as_str() {
                            out.push(s.to_string());
                        }
                    } else {
                        refs(v, out);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|v| refs(v, out)),
            _ => {}
        }
    }

    #[test]
    fn every_ref_resolves_to_a_component() {
        let doc = document();
        let mut found = Vec::new();
        refs(&doc, &mut found);
        assert!(!found.is_empty());
        let schemas = doc["components"]["schemas"].as_object().unwrap();
        for r in found {
            let name = r
                .strip_prefix("#/components/schemas/")
                .unwrap_or_else(|| panic!("unexpected ref {r}"));
            assert!(schemas.contains_key(name), "unresolved {r}");
        }
        assert!(schemas.contains_key("SourceEvent"));
        assert!(schemas.contains_key("AdmissionOutcome"));
        assert!(schemas.contains_key("Checkpoint"));
        assert!(schemas.contains_key("RecallRequest"));
        assert!(schemas.contains_key("RecallAnswer"));
        let recall = &doc["paths"]["/v1/recall"]["post"];
        let answers = &recall["responses"]["200"]["content"];
        assert!(answers["application/json"]["schema"].is_object());
        assert_eq!(answers["text/plain"]["schema"]["type"], "string");
        assert!(schemas.contains_key("SearchRequest"));
        assert!(schemas.contains_key("SearchAnswer"));
        assert!(doc["paths"]["/v1/search"]["post"].is_object());
        assert!(schemas.contains_key("SelectRequest"));
        assert!(schemas.contains_key("SelectAnswer"));
        let select = &doc["paths"]["/v1/select"]["post"];
        let answers = &select["responses"]["200"]["content"];
        assert!(answers["application/json"]["schema"].is_object());
        assert_eq!(answers["text/plain"]["schema"]["type"], "string");
        // A caller that has only this document knows what it may ask.
        let guide = select["description"].as_str().unwrap();
        assert!(guide.contains("memory_search('words'"), "{guide}");
        assert!(guide.contains("sem_match(statement_id"), "{guide}");
        assert!(guide.contains("sem_extract(statement_id"), "{guide}");
        assert!(schemas.contains_key("MatchRequest"));
        assert!(schemas.contains_key("MatchAnswer"));
        assert!(doc["paths"]["/v1/match"]["post"].is_object());
    }
}
