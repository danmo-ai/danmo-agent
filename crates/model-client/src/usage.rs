pub use model_types::usage::Usage;
use serde_json::Value;

fn number(value: &Value, pointer: &str) -> u64 {
    value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
}

pub(crate) fn chat(value: &Value) -> Option<Usage> {
    let usage = value.get("usage")?.clone();
    if usage.is_null() {
        return None;
    }
    let input = number(&usage, "/prompt_tokens");
    let output = number(&usage, "/completion_tokens");
    let deepseek_read = number(&usage, "/prompt_cache_hit_tokens");
    let kimi_read = number(&usage, "/cached_tokens");
    let standard_read = number(&usage, "/prompt_tokens_details/cached_tokens");
    let cache_read = if standard_read > 0 {
        standard_read
    } else if deepseek_read > 0 {
        deepseek_read
    } else {
        kimi_read
    };
    let cache_write = number(&usage, "/prompt_tokens_details/cache_write_tokens");
    let search_count = u64::from(number(&usage, "/prompt_tokens_details/search_tokens") > 0);
    let adapter = if deepseek_read > 0 || usage.get("prompt_cache_miss_tokens").is_some() {
        "deepseek_chat"
    } else if usage
        .pointer("/prompt_tokens_details/search_tokens")
        .is_some()
        || usage
            .pointer("/prompt_tokens_details/plugin_tokens")
            .is_some()
    {
        "qianfan_chat"
    } else if kimi_read > 0
        || usage
            .pointer("/prompt_tokens_details/cache_write_tokens")
            .is_some()
    {
        "kimi_chat"
    } else {
        "openai_chat"
    };
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: number(&usage, "/total_tokens").max(input + output),
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: number(&usage, "/completion_tokens_details/reasoning_tokens"),
        search_count,
        adapter: Some(adapter.into()),
    })
}

pub(crate) fn responses(value: &Value) -> Option<Usage> {
    let usage = value.get("usage")?.clone();
    if usage.is_null() {
        return None;
    }
    let input = number(&usage, "/input_tokens");
    let output = number(&usage, "/output_tokens");
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: number(&usage, "/total_tokens").max(input + output),
        cache_read_tokens: number(&usage, "/input_tokens_details/cached_tokens"),
        cache_write_tokens: 0,
        reasoning_tokens: number(&usage, "/output_tokens_details/reasoning_tokens"),
        search_count: 0,
        adapter: Some("openai_responses".into()),
    })
}

pub(crate) fn anthropic(value: &Value) -> Option<Usage> {
    let usage = value.get("usage")?.clone();
    let direct = number(&usage, "/input_tokens");
    let cache_read = number(&usage, "/cache_read_input_tokens");
    let cache_write = number(&usage, "/cache_creation_input_tokens");
    let output = number(&usage, "/output_tokens");
    let input = direct + cache_read + cache_write;
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input + output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: 0,
        search_count: number(&usage, "/server_tool_use/web_search_requests"),
        adapter: Some("anthropic_messages".into()),
    })
}

pub(crate) fn gemini(value: &Value) -> Option<Usage> {
    let usage = value.get("usageMetadata")?.clone();
    let thoughts = number(&usage, "/thoughtsTokenCount");
    let candidates = number(&usage, "/candidatesTokenCount");
    let input = number(&usage, "/promptTokenCount") + number(&usage, "/toolUsePromptTokenCount");
    let output = candidates + thoughts;
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: number(&usage, "/totalTokenCount").max(input + output),
        cache_read_tokens: number(&usage, "/cachedContentTokenCount"),
        cache_write_tokens: 0,
        reasoning_tokens: thoughts,
        search_count: 0,
        adapter: Some("gemini".into()),
    })
}

pub(crate) fn merge_anthropic(base: &mut Option<Usage>, value: &Value) {
    let Some(next) = anthropic(value) else {
        return;
    };
    match base {
        None => *base = Some(next),
        Some(current) => {
            current.input_tokens = current.input_tokens.max(next.input_tokens);
            current.output_tokens = next.output_tokens;
            current.total_tokens = current.input_tokens + current.output_tokens;
            current.cache_read_tokens = current.cache_read_tokens.max(next.cache_read_tokens);
            current.cache_write_tokens = current.cache_write_tokens.max(next.cache_write_tokens);
            current.search_count = next.search_count;
        }
    }
}
