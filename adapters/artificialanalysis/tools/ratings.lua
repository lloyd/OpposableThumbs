local PAGES = 10
local want = args.query and string.lower(args.query) or nil
local limit = math.max(args.limit or 20, 1)

local function need(r)
  if r.status == 401 or r.status == 403 then
    error(
      "Artificial Analysis needs a free API key: call sign_in with connection artificialanalysis. Keys are made at https://artificialanalysis.ai/api-key-management-redirect"
    )
  end
  if r.status ~= 200 then
    local e = type(r.body) == "table" and (r.body.error or r.body.message)
    error("Artificial Analysis answered " .. r.status .. ": " .. (type(e) == "string" and e or "no reason given"))
  end
  return r.body
end

local out, version = {}, nil
for page = 1, PAGES do
  local body = need(ops.models({page = page}))
  version = version or body.intelligence_index_version
  for _, m in ipairs(body.data or {}) do
    local index = m.evaluations and m.evaluations.artificial_analysis_intelligence_index
    local maker = m.model_creator and m.model_creator.name or ""
    local hay = string.lower((m.name or "") .. " " .. maker)
    if index and (not want or string.find(hay, want, 1, true)) then
      local p = m.pricing or {}
      local cost = m.artificial_analysis_intelligence_index_cost
      local per_task = cost and cost.cost_per_task and cost.cost_per_task.total_cost
      table.insert(out, {
        name = m.name,
        maker = maker,
        intelligence = index,
        input_per_1m = p.price_1m_input_tokens,
        output_per_1m = p.price_1m_output_tokens,
        cost_per_task = per_task,
      })
    end
  end
  if not (body.pagination and body.pagination.has_more) then
    break
  end
end
table.sort(out, function(a, b)
  if a.intelligence ~= b.intelligence then
    return a.intelligence > b.intelligence
  end
  return a.name < b.name
end)
while #out > limit do
  table.remove(out)
end
return {
  source = "Artificial Analysis (https://artificialanalysis.ai/)",
  index_version = version,
  models = json.array(out),
}
