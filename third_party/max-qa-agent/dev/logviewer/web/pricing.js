"use strict";

const TokenCosts = (() => {
  const storageKey = "context-lens.pricing.v1";
  const checkedAt = "2026-10-27";
  const presets = [
    {
      id: "qwen3.8-flash", label: "Qwen3.8 Flash · 国际区 / Singapore",
      currency: "USD", input: .15, cached: null, write: null, output: .47,
      maxInput: 1000000, source: "https://www.alibabacloud.com/help/en/model-studio/model-pricing",
      note: "标准非 Batch 报价，输入不超过 100 万 token；缓存方式和区域影响价格，缓存读写单价请按实际账单配置。",
    },
    {
      id: "gpt-4o-mini", label: "GPT-4o mini · 标准 API",
      currency: "USD", input: .15, cached: .075, write: null, output: .6,
      maxInput: null, source: "https://developers.openai.com/api/docs/models/gpt-4o-mini",
      note: "标准文本 API 参考价，不含 Batch / Flex、税费及独立工具费用。",
    },
    {
      id: "gpt-4.1-mini", label: "GPT-4.1 mini · 标准 API",
      currency: "USD", input: .4, cached: .1, write: null, output: 1.6,
      maxInput: null, source: "https://developers.openai.com/api/docs/models/gpt-4.1-mini",
      note: "标准文本 API 参考价，不含 Batch / Flex、税费及独立工具费用。",
    },
  ];

  function presetForModel(model) {
    const name = model.toLowerCase();
    return presets.find((preset) => name === preset.id
      || (preset.id.startsWith("gpt-") && name.startsWith(`${preset.id}-`)
        && /^\d{4}-\d{2}-\d{2}$/.test(name.slice(preset.id.length + 1))));
  }

  function fromPreset(id, reference) {
    const preset = presets.find((entry) => entry.id === id);
    if (!preset) throw new TypeError("未知的单价模板。");
    const { currency, input, cached, write, output } = preset;
    return { preset: id, currency, input, cached, write, output, reference };
  }

  function defaultPrice(model) {
    const exact = presetForModel(model);
    const preset = exact || presets.find((entry) => entry.id === (model.toLowerCase().includes("qwen") ? "qwen3.8-flash" : "gpt-4o-mini"));
    return fromPreset(preset.id, true);
  }

  function validatePrice(price) {
    if (!price || typeof price !== "object" || Array.isArray(price)
      || !["USD", "CNY"].includes(price.currency)
      || !["custom", ...presets.map((entry) => entry.id)].includes(price.preset)
      || typeof price.reference !== "boolean") {
      throw new TypeError("单价配置的模板、币种或参考价标记无效。");
    }
    for (const key of ["input", "output", "cached", "write"]) {
      const value = price[key];
      if (value === null && ["cached", "write"].includes(key)) continue;
      if (typeof value !== "number" || !Number.isFinite(value) || value < 0 || value > Number.MAX_SAFE_INTEGER) {
        throw new TypeError("单价必须为有效的非负数；缓存读写价可留空，输入和输出价不可留空。");
      }
    }
    return Object.fromEntries(["preset", "currency", "input", "cached", "write", "output", "reference"].map((key) => [key, price[key]]));
  }

  function parseConfigurations(raw) {
    if (raw === null) return new Map();
    const data = JSON.parse(raw);
    if (!data || data.version !== 1 || !Array.isArray(data.models)) throw new TypeError("单价存储格式无效。");
    const result = new Map();
    for (const item of data.models) {
      if (!item || typeof item.model !== "string" || result.has(item.model)) throw new TypeError("单价配置包含无效或重复的模型。");
      result.set(item.model, validatePrice(item.price));
    }
    return result;
  }

  function serializeConfigurations(configurations) {
    return JSON.stringify({
      version: 1,
      models: [...configurations].map(([model, price]) => ({ model, price: validatePrice(price) })),
    });
  }

  function validCount(count) {
    if (count === null || count === undefined) return null;
    if (!Number.isSafeInteger(count.value) || count.value < 0 || !["reported", "estimated"].includes(count.source)
      || typeof count.partial !== "boolean") throw new TypeError("日志的 token 统计格式无效。");
    return count;
  }

  function quote(round, price) {
    validatePrice(price);
    const input = validCount(round.tokens?.input), output = validCount(round.tokens?.output);
    const preset = presets.find((entry) => entry.id === price.preset);
    if (preset?.maxInput && input && input.value > preset.maxInput) {
      return { amount: null, currency: price.currency, partial: true, reason: "超出默认报价的输入范围，请配置实际单价。", reference: price.reference };
    }
    if (!input && !output) {
      return { amount: null, currency: price.currency, partial: true, reason: "输入和输出用量均不可用。", reference: price.reference };
    }
    const billableInput = input && !round.tokens?.unpriced_input, billableOutput = output && !round.tokens?.unpriced_output;
    if (!billableInput && !billableOutput) {
      return { amount: null, currency: price.currency, partial: true, reason: "用量含多模态或独立缓存计费信息，普通文本单价不适用。", reference: price.reference };
    }
    const cached = round.tokens?.cached_input ?? 0, write = round.tokens?.cache_write_input ?? 0;
    for (const value of [cached, write]) {
      if (!Number.isSafeInteger(value) || value < 0) throw new TypeError("日志的缓存 token 统计无效。");
    }
    if ((cached || write) && (!input || input.source !== "reported" || cached + write > input.value)) {
      throw new TypeError("缓存 token 必须是已上报输入总量的子集。");
    }
    let inputAmount = null;
    if (billableInput) {
      inputAmount = ((input.value - cached - write) * price.input
        + cached * (price.cached ?? price.input) + write * (price.write ?? price.input)) / 1000000;
    }
    const outputAmount = billableOutput ? output.value * price.output / 1000000 : null;
    const amount = (inputAmount ?? 0) + (outputAmount ?? 0);
    if (!Number.isFinite(amount)) throw new TypeError("费用超过可计算范围，请检查单价和用量。");
    return {
      amount, inputAmount, outputAmount, currency: price.currency, cached, write,
      partial: !billableInput || !billableOutput || input.partial || output.partial,
      estimated: input?.source === "estimated" || output?.source === "estimated",
      cacheAssumed: Boolean(billableInput) && (round.tokens?.cached_input == null || price.cached === null && cached > 0 || price.write === null && write > 0),
      reference: price.reference,
      reason: round.tokens?.unpriced_input || round.tokens?.unpriced_output ? "用量含多模态或独立缓存计费信息；对应方向未计价，仅展示可计价的文本部分。" : "",
    };
  }

  function summarize(rounds, configurations) {
    const result = {
      input: { reported: 0, estimated: 0, reportedRounds: 0, estimatedRounds: 0, missing: 0, partial: 0 },
      output: { reported: 0, estimated: 0, reportedRounds: 0, estimatedRounds: 0, missing: 0, partial: 0 },
      reportedRounds: 0, estimatedRounds: 0, partialRounds: 0,
      referenceRounds: 0, unpricedRounds: 0, cacheAssumedRounds: 0,
      cached: 0, write: 0, currencies: new Map(), models: new Map(),
    };
    for (const round of rounds) {
      for (const side of ["input", "output"]) {
        const count = validCount(round.tokens?.[side]);
        if (count) {
          result[side][count.source] += count.value;
          result[side][`${count.source}Rounds`]++;
          if (!Number.isSafeInteger(result[side][count.source])) throw new TypeError("累计 token 超过安全整数范围。");
          if (count.partial) result[side].partial++;
        } else result[side].missing++;
      }
      const input = round.tokens?.input, output = round.tokens?.output;
      for (const side of ["input", "output"]) {
        if (!Number.isSafeInteger(result[side].reported + result[side].estimated)) throw new TypeError("累计 token 超过安全整数范围。");
      }
      if (input?.source === "reported" && output?.source === "reported" && !input.partial && !output.partial) result.reportedRounds++;
      if (input?.source === "estimated" || output?.source === "estimated") result.estimatedRounds++;
      const price = configurations.get(round.model) || defaultPrice(round.model || "");
      const cost = quote(round, price);
      if (cost.reference) result.referenceRounds++;
      if (cost.partial) result.partialRounds++;
      if (cost.cacheAssumed) result.cacheAssumedRounds++;
      result.cached += round.tokens?.cached_input ?? 0;
      result.write += round.tokens?.cache_write_input ?? 0;
      if (!result.models.has(round.model)) result.models.set(round.model, { model: round.model, rounds: 0, amount: 0, priced: 0, partial: 0, currency: price.currency });
      const model = result.models.get(round.model);
      model.rounds++;
      if (cost.partial) model.partial++;
      if (cost.amount === null) {
        result.unpricedRounds++;
        continue;
      }
      model.amount += cost.amount;
      model.priced++;
      if (!result.currencies.has(cost.currency)) result.currencies.set(cost.currency, { currency: cost.currency, amount: 0, rounds: 0 });
      const currency = result.currencies.get(cost.currency);
      currency.amount += cost.amount;
      if (!Number.isFinite(currency.amount) || !Number.isFinite(model.amount)) throw new TypeError("累计费用超过可计算范围。");
      currency.rounds++;
    }
    return result;
  }

  return { storageKey, checkedAt, presets, fromPreset, defaultPrice, validatePrice, parseConfigurations, serializeConfigurations, quote, summarize };
})();
