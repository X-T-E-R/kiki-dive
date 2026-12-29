export const COORDINATE_MODES = ['normalized_1000', 'normalized_01', 'target_pixels', 'image_pixels'];
export const OPERATION_MODES = ['preferred', 'background_strict', 'foreground', 'isolated'];
export const DRIVER_BACKENDS = ['auto', 'rust-bridge', 'legacy'];
export const REASONING_EFFORTS = ['off', 'none', 'xlow', 'low', 'medium', 'high', 'xhigh', '2xhigh', '3xhigh', 'max'];
export const OPERATOR_CONTRACT_MODES = ['observe', 'read_only', 'execute'];
export const OPERATOR_ENGINES = ['auto', 'byok', 'skydive'];
export const OPERATOR_CONTEXT_MODES = ['direct', 'summary'];
export const OPERATOR_DELIVERY_MODES = ['queue', 'steer'];
export const OPERATOR_EVIDENCE_MODES = ['metadata', 'screenshot'];
export const OPERATOR_SURFACE_LAYOUTS = ['auto', 'single', 'split', 'grid', 'strip'];
export const OPERATOR_TILE_MODES = ['direct', 'observe', 'select_only', 'proposal_only'];
export const OPERATOR_CRITERION_WHEN = ['final', 'checkpoint'];
export const OPERATOR_DISCOVER_SCOPES = ['summary', 'models', 'targets', 'tools', 'schema'];
export const OPERATOR_CONTROL_V1_OPS = ['status', 'steer', 'cancel'];
export const OPERATOR_CONTROL_V2_OPS = ['discover', 'list', 'status', 'inspect', 'artifact', 'wait', 'cancel'];
export const OPERATOR_CONTROL_OPS = ['discover', 'list', 'status', 'inspect', 'artifact', 'wait', 'cancel', 'steer'];
export const OPERATOR_MAX_SAFE_INT = 9007199254740991;
export const DEFAULT_AUTO_YIELD_THRESHOLD_PX = 48;

const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export const OPERATOR_TASK_CONTRACT_SCHEMA = {
  type: 'object',
  additionalProperties: false,
  required: ['schema_version', 'goal', 'mode', 'acceptance_criteria'],
  properties: {
    schema_version: { type: 'integer', enum: [1, 2] },
    goal: { type: 'string', minLength: 1 },
    mode: { type: 'string', enum: OPERATOR_CONTRACT_MODES },
    engine: { type: 'string', enum: OPERATOR_ENGINES },
    provider: { type: 'string' },
    model: { type: 'string' },
    reasoning_effort: { type: 'string' },
    context_mode: { type: 'string', enum: OPERATOR_CONTEXT_MODES },
    target: { type: ['string', 'null'] },
    surfaces: { type: 'object' },
    tools: { type: 'array', items: { type: 'string' } },
    skills: { type: 'array', items: { type: 'string' } },
    allowed_side_effects: { type: 'array', items: { type: 'string' } },
    forbidden_actions: { type: 'array', items: { type: 'string' } },
    caller_context: { type: 'string' },
    budget: { type: 'object' },
    evidence_mode: { type: 'string', enum: OPERATOR_EVIDENCE_MODES },
    resume_from: { type: 'string', format: 'uuid' },
    acceptance_criteria: {
      type: 'array',
      minItems: 1,
      items: { type: 'object', required: ['id', 'description'] },
    },
  },
  not: { required: ['target', 'surfaces'] },
};

export const OPERATOR_CONTROL_SCHEMA = {
  type: 'object',
  required: ['op'],
  additionalProperties: false,
  properties: {
    op: { type: 'string', enum: OPERATOR_CONTROL_OPS },
    scope: { type: 'string', enum: OPERATOR_DISCOVER_SCOPES },
    topic: { type: 'string' },
    engine: { type: 'string', enum: OPERATOR_ENGINES },
    provider: { type: 'string' },
    target: { type: 'string' },
    refresh: { type: 'boolean' },
    session_id: { type: 'string', format: 'uuid' },
    task_id: { type: 'string', format: 'uuid' },
    submission_id: { type: 'string', format: 'uuid' },
    active: { type: 'boolean' },
    active_only: { type: 'boolean' },
    after_seq: { type: 'integer', minimum: 0 },
    cursor: { type: 'string' },
    limit: { type: 'integer', minimum: 1 },
    artifact_id: { type: 'string' },
    offset: { type: 'integer', minimum: 0 },
    length: { type: 'integer', minimum: 1 },
    tasks: { type: 'array', minItems: 1, items: { type: 'string', format: 'uuid' } },
    wait_ms: { type: 'integer', minimum: 0 },
    text: { type: 'string', minLength: 1 },
  },
};

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function isNonBlankString(value) {
  return typeof value === 'string' && /\S/.test(value);
}

function isSafeIntInRange(value, min, max = OPERATOR_MAX_SAFE_INT) {
  return typeof value === 'number' && Number.isInteger(value) && value >= min && value <= max;
}

export function isUuidString(value) {
  return typeof value === 'string' && UUID_PATTERN.test(value.trim());
}

function invalidInput(detail, error = 'invalid_input') {
  return { ok: false, error, detail };
}

const CONTRACT_V1_ALLOWED_KEYS = new Set([
  'schema_version',
  'goal',
  'mode',
  'acceptance_criteria',
  'allowed_side_effects',
  'forbidden_actions',
  'target',
  'surfaces',
  'engine',
  'reasoning_effort',
  'budget',
  'caller_context',
  'resume_from',
  'evidence_mode',
]);
const CONTRACT_V2_ALLOWED_KEYS = new Set([
  ...CONTRACT_V1_ALLOWED_KEYS,
  'provider',
  'model',
  'context_mode',
  'tools',
  'skills',
]);
const CRITERION_V1_ALLOWED_KEYS = new Set(['id', 'description', 'tile', 'when', 'check']);
const CRITERION_V2_ALLOWED_KEYS = new Set([...CRITERION_V1_ALLOWED_KEYS, 'wait_for']);
const WAIT_FOR_ALLOWED_KEYS = new Set(['check', 'timeout_ms', 'poll_interval_ms', 'stable_samples']);
const WINDOW_TITLE_CHECK_KEYS = new Set(['kind', 'title']);
const AX_VALUE_CHECK_KEYS = new Set(['kind', 'window_title', 'role', 'label', 'value']);
const WINDOW_PRESENT_CHECK_KEYS = new Set(['kind', 'title', 'exists']);
const AX_PRESENT_CHECK_KEYS = new Set(['kind', 'window_title', 'role', 'label', 'exists']);
const TEXT_CONTAINS_CHECK_KEYS = new Set(['kind', 'text', 'window_title']);
const SURFACES_ALLOWED_KEYS = new Set(['layout', 'main', 'tiles']);
const TILE_ALLOWED_KEYS = new Set(['id', 'ref', 'mode']);
const BUDGET_ALLOWED_KEYS = new Set(['timeout_ms', 'max_cost_micro_usd']);

function validateCriterionCheck(check, label, { allowV2Checks = false } = {}) {
  if (!isPlainObject(check)) {
    return invalidInput(`${label} must be an object.`);
  }
  if (check.kind === 'window_title_eq') {
    for (const key of Object.keys(check)) {
      if (!WINDOW_TITLE_CHECK_KEYS.has(key)) {
        return invalidInput(`Unknown window_title_eq check field "${key}".`);
      }
    }
    if (!isNonBlankString(check.title)) {
      return invalidInput(`${label}.title must be a non-blank string.`);
    }
    return { ok: true };
  }
  if (check.kind === 'ax_value_eq') {
    for (const key of Object.keys(check)) {
      if (!AX_VALUE_CHECK_KEYS.has(key)) {
        return invalidInput(`Unknown ax_value_eq check field "${key}".`);
      }
    }
    for (const reqKey of ['window_title', 'role', 'label', 'value']) {
      if (!isNonBlankString(check[reqKey])) {
        return invalidInput(`${label}.${reqKey} must be a non-blank string.`);
      }
    }
    return { ok: true };
  }
  if (allowV2Checks && check.kind === 'window_present') {
    for (const key of Object.keys(check)) {
      if (!WINDOW_PRESENT_CHECK_KEYS.has(key)) {
        return invalidInput(`Unknown window_present check field "${key}".`);
      }
    }
    if (!isNonBlankString(check.title)) {
      return invalidInput(`${label}.title must be a non-blank string.`);
    }
    if (check.exists !== undefined && typeof check.exists !== 'boolean') {
      return invalidInput(`${label}.exists must be a boolean.`);
    }
    return { ok: true };
  }
  if (allowV2Checks && check.kind === 'ax_present') {
    for (const key of Object.keys(check)) {
      if (!AX_PRESENT_CHECK_KEYS.has(key)) {
        return invalidInput(`Unknown ax_present check field "${key}".`);
      }
    }
    for (const reqKey of ['window_title', 'role', 'label']) {
      if (!isNonBlankString(check[reqKey])) {
        return invalidInput(`${label}.${reqKey} must be a non-blank string.`);
      }
    }
    if (check.exists !== undefined && typeof check.exists !== 'boolean') {
      return invalidInput(`${label}.exists must be a boolean.`);
    }
    return { ok: true };
  }
  if (allowV2Checks && check.kind === 'text_contains') {
    for (const key of Object.keys(check)) {
      if (!TEXT_CONTAINS_CHECK_KEYS.has(key)) {
        return invalidInput(`Unknown text_contains check field "${key}".`);
      }
    }
    if (!isNonBlankString(check.text)) {
      return invalidInput(`${label}.text must be a non-blank string.`);
    }
    if (check.window_title !== undefined && !isNonBlankString(check.window_title)) {
      return invalidInput(`${label}.window_title must be a non-blank string.`);
    }
    return { ok: true };
  }
  const allowedKinds = allowV2Checks
    ? '"window_title_eq", "ax_value_eq", "window_present", "ax_present", or "text_contains"'
    : '"window_title_eq" or "ax_value_eq"';
  return invalidInput(`${label}.kind must be ${allowedKinds}.`);
}

function validateWaitForSpec(waitFor, label) {
  if (!isPlainObject(waitFor)) {
    return invalidInput(`${label} must be an object.`);
  }
  for (const key of Object.keys(waitFor)) {
    if (!WAIT_FOR_ALLOWED_KEYS.has(key)) {
      return invalidInput(`Unknown wait_for field "${key}".`);
    }
  }
  const checkRes = validateCriterionCheck(waitFor.check, `${label}.check`, { allowV2Checks: true });
  if (!checkRes.ok) return checkRes;
  if (waitFor.timeout_ms !== undefined && !isSafeIntInRange(waitFor.timeout_ms, 0)) {
    return invalidInput(`${label}.timeout_ms must be a non-negative safe integer.`);
  }
  if (waitFor.poll_interval_ms !== undefined && !isSafeIntInRange(waitFor.poll_interval_ms, 1)) {
    return invalidInput(`${label}.poll_interval_ms must be a positive safe integer.`);
  }
  if (waitFor.stable_samples !== undefined && !isSafeIntInRange(waitFor.stable_samples, 1)) {
    return invalidInput(`${label}.stable_samples must be a positive safe integer.`);
  }
  return { ok: true };
}

export function validateOperatorTaskContract(contract) {
  if (!isPlainObject(contract)) {
    return invalidInput('contract must be a JSON object.');
  }
  if (contract.schema_version !== 1 && contract.schema_version !== 2) {
    return invalidInput('contract.schema_version must be 1 or 2.');
  }
  const isV2 = contract.schema_version === 2;
  const allowedKeys = isV2 ? CONTRACT_V2_ALLOWED_KEYS : CONTRACT_V1_ALLOWED_KEYS;
  for (const key of Object.keys(contract)) {
    if (!allowedKeys.has(key)) {
      return invalidInput(`Unknown contract field "${key}" for schema_version ${contract.schema_version}.`);
    }
  }
  if (!isNonBlankString(contract.goal)) {
    return invalidInput('contract.goal must be a non-blank string.');
  }
  if (!OPERATOR_CONTRACT_MODES.includes(contract.mode)) {
    return invalidInput(`contract.mode must be one of: ${OPERATOR_CONTRACT_MODES.join(', ')}.`);
  }
  if (contract.target !== undefined && contract.surfaces !== undefined) {
    return invalidInput('contract cannot specify both target and surfaces.');
  }
  if (contract.target !== undefined) {
    if (contract.target === null) {
      if (!isV2) {
        return invalidInput('contract.target=null (pure-tools mode) requires schema_version 2.');
      }
    } else if (!isNonBlankString(contract.target)) {
      return invalidInput('contract.target must be a non-blank string (or null for schema_version 2 pure-tools).');
    }
  }
  if (contract.engine !== undefined && !OPERATOR_ENGINES.includes(contract.engine)) {
    return invalidInput(`contract.engine must be one of: ${OPERATOR_ENGINES.join(', ')}.`);
  }
  if (isV2) {
    if (contract.provider !== undefined) {
      if (!isNonBlankString(contract.provider)) {
        return invalidInput('contract.provider must be a non-blank string.');
      }
      if (contract.engine === 'skydive') {
        return invalidInput('contract.provider is only valid for BYOK routes and cannot be combined with engine="skydive".', 'incompatible_selection');
      }
    }
    if (contract.model !== undefined && !isNonBlankString(contract.model)) {
      return invalidInput('contract.model must be a non-blank string.');
    }
    if (contract.context_mode !== undefined && !OPERATOR_CONTEXT_MODES.includes(contract.context_mode)) {
      return invalidInput(`contract.context_mode must be one of: ${OPERATOR_CONTEXT_MODES.join(', ')}.`);
    }
    if (contract.tools !== undefined) {
      if (!Array.isArray(contract.tools) || !contract.tools.every(isNonBlankString)) {
        return invalidInput('contract.tools must be an array of non-blank strings.');
      }
    }
    if (contract.skills !== undefined) {
      if (!Array.isArray(contract.skills) || !contract.skills.every(isNonBlankString)) {
        return invalidInput('contract.skills must be an array of non-blank strings.');
      }
    }
  }
  if (contract.allowed_side_effects !== undefined) {
    if (!Array.isArray(contract.allowed_side_effects) || !contract.allowed_side_effects.every(isNonBlankString)) {
      return invalidInput('contract.allowed_side_effects must be an array of non-blank strings.');
    }
  }
  const sideEffects = contract.allowed_side_effects ?? [];
  if (contract.mode === 'execute' && sideEffects.length === 0) {
    return invalidInput('contract.mode="execute" requires a non-empty allowed_side_effects array.');
  }
  if (contract.mode !== 'execute' && sideEffects.length > 0) {
    return invalidInput(`contract.mode="${contract.mode}" cannot include allowed_side_effects.`);
  }
  if (contract.forbidden_actions !== undefined) {
    if (!Array.isArray(contract.forbidden_actions) || !contract.forbidden_actions.every(isNonBlankString)) {
      return invalidInput('contract.forbidden_actions must be an array of non-blank strings.');
    }
  }

  let declaredTileIds = null;
  if (contract.surfaces !== undefined) {
    if (!isPlainObject(contract.surfaces)) {
      return invalidInput('contract.surfaces must be an object.');
    }
    for (const key of Object.keys(contract.surfaces)) {
      if (!SURFACES_ALLOWED_KEYS.has(key)) {
        return invalidInput(`Unknown contract.surfaces field "${key}".`);
      }
    }
    if (contract.surfaces.layout !== undefined && !OPERATOR_SURFACE_LAYOUTS.includes(contract.surfaces.layout)) {
      return invalidInput(`contract.surfaces.layout must be one of: ${OPERATOR_SURFACE_LAYOUTS.join(', ')}.`);
    }
    if (contract.surfaces.main !== undefined && !isNonBlankString(contract.surfaces.main)) {
      return invalidInput('contract.surfaces.main must be a non-blank string.');
    }
    if (!Array.isArray(contract.surfaces.tiles) || contract.surfaces.tiles.length === 0) {
      return invalidInput('contract.surfaces.tiles must be a non-empty array.');
    }
    declaredTileIds = new Set();
    const seenTileIdsLower = new Set();
    for (let i = 0; i < contract.surfaces.tiles.length; i += 1) {
      const tile = contract.surfaces.tiles[i];
      if (!isPlainObject(tile)) {
        return invalidInput(`contract.surfaces.tiles[${i}] must be an object.`);
      }
      for (const key of Object.keys(tile)) {
        if (!TILE_ALLOWED_KEYS.has(key)) {
          return invalidInput(`Unknown contract.surfaces.tiles[${i}] field "${key}".`);
        }
      }
      if (!isNonBlankString(tile.id)) {
        return invalidInput(`contract.surfaces.tiles[${i}].id must be a non-blank string.`);
      }
      const lowerId = tile.id.toLowerCase();
      if (seenTileIdsLower.has(lowerId)) {
        return invalidInput(`Duplicate tile id "${tile.id}" in contract.surfaces.tiles.`);
      }
      seenTileIdsLower.add(lowerId);
      declaredTileIds.add(tile.id);
      if (!isNonBlankString(tile.ref)) {
        return invalidInput(`contract.surfaces.tiles[${i}].ref must be a non-blank string.`);
      }
      if (!OPERATOR_TILE_MODES.includes(tile.mode)) {
        return invalidInput(`contract.surfaces.tiles[${i}].mode must be one of: ${OPERATOR_TILE_MODES.join(', ')}.`);
      }
      if (contract.mode === 'observe' && tile.mode === 'direct') {
        return invalidInput(`contract.mode="observe" cannot include a direct surface tile ("${tile.id}").`);
      }
    }
    if (contract.surfaces.main !== undefined && !declaredTileIds.has(contract.surfaces.main)) {
      return invalidInput(`contract.surfaces.main "${contract.surfaces.main}" does not match any declared tile id.`);
    }
  }

  if (!Array.isArray(contract.acceptance_criteria) || contract.acceptance_criteria.length === 0) {
    return invalidInput('contract.acceptance_criteria must be a non-empty array.');
  }
  const criterionAllowedKeys = isV2 ? CRITERION_V2_ALLOWED_KEYS : CRITERION_V1_ALLOWED_KEYS;
  const seenCriteriaIds = new Set();
  for (let i = 0; i < contract.acceptance_criteria.length; i += 1) {
    const criterion = contract.acceptance_criteria[i];
    if (!isPlainObject(criterion)) {
      return invalidInput(`contract.acceptance_criteria[${i}] must be an object.`);
    }
    for (const key of Object.keys(criterion)) {
      if (!criterionAllowedKeys.has(key)) {
        return invalidInput(`Unknown contract.acceptance_criteria[${i}] field "${key}".`);
      }
    }
    if (!isNonBlankString(criterion.id)) {
      return invalidInput(`contract.acceptance_criteria[${i}].id must be a non-blank string.`);
    }
    if (seenCriteriaIds.has(criterion.id)) {
      return invalidInput(`Duplicate acceptance criterion id "${criterion.id}".`);
    }
    seenCriteriaIds.add(criterion.id);
    if (!isNonBlankString(criterion.description)) {
      return invalidInput(`contract.acceptance_criteria[${i}].description must be a non-blank string.`);
    }
    if (criterion.when !== undefined && !OPERATOR_CRITERION_WHEN.includes(criterion.when)) {
      return invalidInput(`contract.acceptance_criteria[${i}].when must be one of: ${OPERATOR_CRITERION_WHEN.join(', ')}.`);
    }
    if (criterion.tile !== undefined) {
      if (!isNonBlankString(criterion.tile)) {
        return invalidInput(`contract.acceptance_criteria[${i}].tile must be a non-blank string.`);
      }
      if (!declaredTileIds || !declaredTileIds.has(criterion.tile)) {
        return invalidInput(`contract.acceptance_criteria[${i}].tile "${criterion.tile}" does not reference a declared surface tile.`);
      }
    } else if (declaredTileIds && declaredTileIds.size > 1) {
      return invalidInput(`contract.acceptance_criteria[${i}] must specify tile when multiple surfaces are declared.`);
    }
    if (criterion.check !== undefined) {
      const checkRes = validateCriterionCheck(criterion.check, `contract.acceptance_criteria[${i}].check`, { allowV2Checks: isV2 });
      if (!checkRes.ok) return checkRes;
    }
    if (criterion.wait_for !== undefined) {
      const wfRes = validateWaitForSpec(criterion.wait_for, `contract.acceptance_criteria[${i}].wait_for`);
      if (!wfRes.ok) return wfRes;
    }
  }

  if (contract.reasoning_effort !== undefined) {
    if (isV2) {
      if (!isNonBlankString(contract.reasoning_effort)) {
        return invalidInput('contract.reasoning_effort must be a non-blank string.');
      }
    } else if (!REASONING_EFFORTS.includes(contract.reasoning_effort)) {
      return invalidInput(`contract.reasoning_effort must be one of: ${REASONING_EFFORTS.join(', ')}.`);
    }
  }
  if (contract.budget !== undefined) {
    if (!isPlainObject(contract.budget)) {
      return invalidInput('contract.budget must be an object.');
    }
    for (const key of Object.keys(contract.budget)) {
      if (!BUDGET_ALLOWED_KEYS.has(key)) {
        return invalidInput(`Unknown contract.budget field "${key}".`);
      }
    }
    if (contract.budget.timeout_ms !== undefined && !isSafeIntInRange(contract.budget.timeout_ms, 0)) {
      return invalidInput('contract.budget.timeout_ms must be a non-negative safe integer.');
    }
    if (contract.budget.max_cost_micro_usd !== undefined && !isSafeIntInRange(contract.budget.max_cost_micro_usd, 0)) {
      return invalidInput('contract.budget.max_cost_micro_usd must be a non-negative safe integer.');
    }
  }
  if (contract.caller_context !== undefined && typeof contract.caller_context !== 'string') {
    return invalidInput('contract.caller_context must be a string.');
  }
  if (contract.resume_from !== undefined && !isUuidString(contract.resume_from)) {
    return invalidInput('contract.resume_from must be a valid UUID string.');
  }
  if (contract.evidence_mode !== undefined && !OPERATOR_EVIDENCE_MODES.includes(contract.evidence_mode)) {
    return invalidInput(`contract.evidence_mode must be one of: ${OPERATOR_EVIDENCE_MODES.join(', ')}.`);
  }

  return { ok: true, value: contract };
}

const DIVE_RUN_V2_ENVELOPE_KEYS = new Set([
  'session_id',
  'submission_id',
  'message',
  'delivery_mode',
  'expected_task_id',
  'reply_to',
  'handoff_from',
]);
const DIVE_RUN_OPERATOR_ONLY_KEYS = new Set(['contract', 'detach', 'taskId', ...DIVE_RUN_V2_ENVELOPE_KEYS]);
const DIVE_RUN_LEGACY_ONLY_KEYS = new Set(['prompt', 'headless', 'reasoningEffort', 'timeoutMs', 'observeAfter', 'targetId']);
const DIVE_RUN_ALL_ALLOWED_KEYS = new Set(['configPath', ...DIVE_RUN_OPERATOR_ONLY_KEYS, ...DIVE_RUN_LEGACY_ONLY_KEYS]);

export function validateDiveRunArgs(rawArgs) {
  if (!isPlainObject(rawArgs)) {
    return invalidInput('dive_run arguments must be an object.');
  }
  const presentKeys = Object.keys(rawArgs).filter((k) => rawArgs[k] !== undefined);
  for (const key of presentKeys) {
    if (!DIVE_RUN_ALL_ALLOWED_KEYS.has(key)) {
      return invalidInput(`Unknown dive_run parameter "${key}".`);
    }
  }
  const presentOperatorKeys = presentKeys.filter((k) => DIVE_RUN_OPERATOR_ONLY_KEYS.has(k));
  const presentLegacyKeys = presentKeys.filter((k) => DIVE_RUN_LEGACY_ONLY_KEYS.has(k));
  if (presentOperatorKeys.length > 0 && presentLegacyKeys.length > 0) {
    return invalidInput(
      `dive_run cannot mix Operator fields (${presentOperatorKeys.join(', ')}) with legacy prompt fields (${presentLegacyKeys.join(', ')}).`,
    );
  }
  if (rawArgs.configPath !== undefined && typeof rawArgs.configPath !== 'string') {
    return invalidInput('dive_run configPath must be a string.');
  }

  if (presentLegacyKeys.length > 0) {
    return {
      ok: true,
      branch: 'prompt',
      args: rawArgs,
    };
  }

  if (presentOperatorKeys.length === 0) {
    return invalidInput('dive_run requires contract, (session_id + message), or legacy prompt.');
  }

  if (rawArgs.detach !== undefined && typeof rawArgs.detach !== 'boolean') {
    return invalidInput('dive_run detach must be a boolean.');
  }
  if (rawArgs.taskId !== undefined && !isUuidString(rawArgs.taskId)) {
    return invalidInput('dive_run taskId must be a valid UUID string.');
  }

  const hasV2EnvelopeKey = presentKeys.some((k) => DIVE_RUN_V2_ENVELOPE_KEYS.has(k));
  const contractVersion = isPlainObject(rawArgs.contract) ? rawArgs.contract.schema_version : undefined;

  // Strict v1 fast path: { contract(schema_version:1), detach?, taskId?, configPath? }
  if (!hasV2EnvelopeKey && rawArgs.contract !== undefined && contractVersion === 1) {
    const contractCheck = validateOperatorTaskContract(rawArgs.contract);
    if (!contractCheck.ok) return contractCheck;
    return {
      ok: true,
      branch: 'contract',
      protocolVersion: 1,
      contract: contractCheck.value,
      detach: rawArgs.detach === true,
      taskId: typeof rawArgs.taskId === 'string' ? rawArgs.taskId.trim() : '',
      configPath: typeof rawArgs.configPath === 'string' ? rawArgs.configPath.trim() : '',
    };
  }

  // If no v2 envelope keys and no contract -> missing contract (e.g. only detach/taskId)
  if (!hasV2EnvelopeKey && rawArgs.contract === undefined) {
    return invalidInput('dive_run parameters detach and taskId require contract or (session_id + message).');
  }

  // If no v2 envelope keys and contract has invalid schema_version (neither 1 nor 2), validateOperatorTaskContract will report clearly
  if (!hasV2EnvelopeKey && rawArgs.contract !== undefined && contractVersion !== 2) {
    const contractCheck = validateOperatorTaskContract(rawArgs.contract);
    if (!contractCheck.ok) return contractCheck;
  }

  // Operator v2 envelope validation (mirrors Rust OperatorRunRequest::validate)
  const hasContract = rawArgs.contract !== undefined;
  const hasMessage = rawArgs.message !== undefined;
  if (hasContract && hasMessage) {
    return invalidInput('dive_run contract and message are mutually exclusive.');
  }
  if (!hasContract && !hasMessage) {
    return invalidInput('dive_run requires either contract or (session_id + message).');
  }
  if (rawArgs.session_id !== undefined && !isUuidString(rawArgs.session_id)) {
    return invalidInput('dive_run session_id must be a valid UUID string.');
  }
  if (rawArgs.submission_id !== undefined && !isUuidString(rawArgs.submission_id)) {
    return invalidInput('dive_run submission_id must be a valid UUID string.');
  }
  if (rawArgs.expected_task_id !== undefined && !isUuidString(rawArgs.expected_task_id)) {
    return invalidInput('dive_run expected_task_id must be a valid UUID string.');
  }
  if (rawArgs.handoff_from !== undefined && !isUuidString(rawArgs.handoff_from)) {
    return invalidInput('dive_run handoff_from must be a valid UUID string.');
  }
  if (rawArgs.delivery_mode !== undefined && !OPERATOR_DELIVERY_MODES.includes(rawArgs.delivery_mode)) {
    return invalidInput(`dive_run delivery_mode must be one of: ${OPERATOR_DELIVERY_MODES.join(', ')}.`);
  }
  const deliveryMode = rawArgs.delivery_mode || 'queue';

  if (rawArgs.session_id !== undefined && rawArgs.handoff_from !== undefined) {
    return invalidInput('dive_run session_id and handoff_from are mutually exclusive.');
  }
  if (hasMessage) {
    if (rawArgs.session_id === undefined) {
      return invalidInput('dive_run message requires an existing session_id.');
    }
    if (!isNonBlankString(rawArgs.message)) {
      return invalidInput('dive_run message must be a non-blank string.');
    }
  }
  let validatedContract;
  if (hasContract) {
    if (deliveryMode === 'steer') {
      return invalidInput('dive_run new contract submissions must use delivery_mode="queue", not "steer".');
    }
    const contractCheck = validateOperatorTaskContract(rawArgs.contract);
    if (!contractCheck.ok) return contractCheck;
    validatedContract = contractCheck.value;
  }
  if (rawArgs.expected_task_id !== undefined && deliveryMode !== 'steer') {
    return invalidInput('dive_run expected_task_id is only valid with delivery_mode="steer".');
  }
  if (rawArgs.reply_to !== undefined) {
    if (!isNonBlankString(rawArgs.reply_to)) {
      return invalidInput('dive_run reply_to must be a non-blank string.');
    }
    if (rawArgs.session_id === undefined) {
      return invalidInput('dive_run reply_to requires session_id.');
    }
  }
  if (rawArgs.handoff_from !== undefined && !hasContract) {
    return invalidInput('dive_run handoff_from requires a new contract.');
  }

  const request = {
    ...(rawArgs.session_id !== undefined ? { session_id: rawArgs.session_id.trim() } : {}),
    ...(rawArgs.submission_id !== undefined ? { submission_id: rawArgs.submission_id.trim() } : {}),
    ...(rawArgs.taskId !== undefined ? { task_id: rawArgs.taskId.trim() } : {}),
    ...(hasMessage ? { message: rawArgs.message } : {}),
    ...(rawArgs.delivery_mode !== undefined ? { delivery_mode: deliveryMode } : {}),
    ...(rawArgs.expected_task_id !== undefined ? { expected_task_id: rawArgs.expected_task_id.trim() } : {}),
    ...(rawArgs.reply_to !== undefined ? { reply_to: rawArgs.reply_to.trim() } : {}),
    ...(rawArgs.handoff_from !== undefined ? { handoff_from: rawArgs.handoff_from.trim() } : {}),
    ...(validatedContract !== undefined ? { contract: validatedContract } : {}),
  };

  return {
    ok: true,
    branch: 'operator_v2',
    protocolVersion: 2,
    request,
    detach: rawArgs.detach === true,
    taskId: typeof rawArgs.taskId === 'string' ? rawArgs.taskId.trim() : '',
    configPath: typeof rawArgs.configPath === 'string' ? rawArgs.configPath.trim() : '',
  };
}

const CONTROL_ALLOWED_KEYS = new Set([
  'op',
  'scope',
  'topic',
  'engine',
  'provider',
  'target',
  'refresh',
  'session_id',
  'task_id',
  'submission_id',
  'active',
  'active_only',
  'after_seq',
  'cursor',
  'limit',
  'artifact_id',
  'offset',
  'length',
  'tasks',
  'wait_ms',
  'text',
]);

function checkAllowedControlKeysForOp(presentKeys, op, allowedSet) {
  for (const key of presentKeys) {
    if (!allowedSet.has(key)) {
      return invalidInput(`dive_control op="${op}" does not accept parameter "${key}".`);
    }
  }
  return null;
}

const CONTROL_DISCOVER_KEYS = new Set(['op', 'scope', 'topic', 'engine', 'provider', 'target', 'refresh', 'cursor', 'limit']);
const CONTROL_LIST_KEYS = new Set(['op', 'cursor', 'limit', 'active_only']);
const CONTROL_STATUS_KEYS = new Set(['op', 'session_id', 'task_id', 'submission_id', 'active', 'after_seq', 'limit']);
const CONTROL_INSPECT_KEYS = new Set(['op', 'session_id', 'task_id', 'cursor', 'limit']);
const CONTROL_ARTIFACT_KEYS = new Set(['op', 'task_id', 'artifact_id', 'offset', 'length']);
const CONTROL_WAIT_KEYS = new Set(['op', 'tasks', 'wait_ms']);
const CONTROL_CANCEL_KEYS = new Set(['op', 'task_id']);
const CONTROL_STEER_KEYS = new Set(['op', 'task_id', 'text', 'submission_id']);

export function validateOperatorControlArgs(rawArgs) {
  if (!isPlainObject(rawArgs)) {
    return invalidInput('dive_control arguments must be an object.');
  }
  const presentKeys = Object.keys(rawArgs).filter((k) => rawArgs[k] !== undefined);
  for (const key of presentKeys) {
    if (!CONTROL_ALLOWED_KEYS.has(key)) {
      return invalidInput(`Unknown dive_control parameter "${key}".`);
    }
  }
  if (!OPERATOR_CONTROL_OPS.includes(rawArgs.op)) {
    return invalidInput(`dive_control.op must be one of: ${OPERATOR_CONTROL_OPS.join(', ')}.`);
  }

  if (rawArgs.op === 'discover') {
    const keyErr = checkAllowedControlKeysForOp(presentKeys, 'discover', CONTROL_DISCOVER_KEYS);
    if (keyErr) return keyErr;
    const scope = rawArgs.scope ?? 'summary';
    if (!OPERATOR_DISCOVER_SCOPES.includes(scope)) {
      return invalidInput(`dive_control.scope must be one of: ${OPERATOR_DISCOVER_SCOPES.join(', ')}.`);
    }
    if (rawArgs.topic !== undefined && !isNonBlankString(rawArgs.topic)) {
      return invalidInput('dive_control.topic must be a non-blank string.');
    }
    if (rawArgs.engine !== undefined && !OPERATOR_ENGINES.includes(rawArgs.engine)) {
      return invalidInput(`dive_control.engine must be one of: ${OPERATOR_ENGINES.join(', ')}.`);
    }
    if (rawArgs.provider !== undefined && !isNonBlankString(rawArgs.provider)) {
      return invalidInput('dive_control.provider must be a non-blank string.');
    }
    if (rawArgs.target !== undefined && !isNonBlankString(rawArgs.target)) {
      return invalidInput('dive_control.target must be a non-blank string.');
    }
    if (rawArgs.refresh !== undefined && typeof rawArgs.refresh !== 'boolean') {
      return invalidInput('dive_control.refresh must be a boolean.');
    }
    if (rawArgs.cursor !== undefined && !isNonBlankString(rawArgs.cursor)) {
      return invalidInput('dive_control.cursor must be a non-blank string.');
    }
    if (rawArgs.limit !== undefined && !isSafeIntInRange(rawArgs.limit, 1)) {
      return invalidInput('dive_control.limit must be a positive safe integer.');
    }
    return {
      ok: true,
      protocolVersion: 2,
      control: {
        op: 'discover',
        scope,
        ...(rawArgs.topic !== undefined ? { topic: rawArgs.topic.trim() } : {}),
        ...(rawArgs.engine !== undefined ? { engine: rawArgs.engine } : {}),
        ...(rawArgs.provider !== undefined ? { provider: rawArgs.provider.trim() } : {}),
        ...(rawArgs.target !== undefined ? { target: rawArgs.target.trim() } : {}),
        ...(rawArgs.refresh === true ? { refresh: true } : {}),
        ...(rawArgs.cursor !== undefined ? { cursor: rawArgs.cursor.trim() } : {}),
        ...(rawArgs.limit !== undefined ? { limit: rawArgs.limit } : {}),
      },
    };
  }

  if (rawArgs.op === 'list') {
    const keyErr = checkAllowedControlKeysForOp(presentKeys, 'list', CONTROL_LIST_KEYS);
    if (keyErr) return keyErr;
    if (rawArgs.cursor !== undefined && !isNonBlankString(rawArgs.cursor)) {
      return invalidInput('dive_control.cursor must be a non-blank string.');
    }
    if (rawArgs.limit !== undefined && !isSafeIntInRange(rawArgs.limit, 1)) {
      return invalidInput('dive_control.limit must be a positive safe integer.');
    }
    if (rawArgs.active_only !== undefined && typeof rawArgs.active_only !== 'boolean') {
      return invalidInput('dive_control.active_only must be a boolean.');
    }
    return {
      ok: true,
      protocolVersion: 2,
      control: {
        op: 'list',
        ...(rawArgs.cursor !== undefined ? { cursor: rawArgs.cursor.trim() } : {}),
        ...(rawArgs.limit !== undefined ? { limit: rawArgs.limit } : {}),
        ...(rawArgs.active_only === true ? { active_only: true } : {}),
      },
    };
  }

  if (rawArgs.op === 'inspect') {
    const keyErr = checkAllowedControlKeysForOp(presentKeys, 'inspect', CONTROL_INSPECT_KEYS);
    if (keyErr) return keyErr;
    if (rawArgs.session_id !== undefined && !isUuidString(rawArgs.session_id)) {
      return invalidInput('dive_control.session_id must be a valid UUID string.');
    }
    if (rawArgs.task_id !== undefined && !isUuidString(rawArgs.task_id)) {
      return invalidInput('dive_control.task_id must be a valid UUID string.');
    }
    if (rawArgs.session_id === undefined && rawArgs.task_id === undefined) {
      return invalidInput('dive_control op="inspect" requires session_id or task_id.');
    }
    if (rawArgs.cursor !== undefined && !isNonBlankString(rawArgs.cursor)) {
      return invalidInput('dive_control.cursor must be a non-blank string.');
    }
    if (rawArgs.limit !== undefined && !isSafeIntInRange(rawArgs.limit, 1)) {
      return invalidInput('dive_control.limit must be a positive safe integer.');
    }
    return {
      ok: true,
      protocolVersion: 2,
      control: {
        op: 'inspect',
        ...(rawArgs.session_id !== undefined ? { session_id: rawArgs.session_id.trim() } : {}),
        ...(rawArgs.task_id !== undefined ? { task_id: rawArgs.task_id.trim() } : {}),
        ...(rawArgs.cursor !== undefined ? { cursor: rawArgs.cursor.trim() } : {}),
        ...(rawArgs.limit !== undefined ? { limit: rawArgs.limit } : {}),
      },
    };
  }

  if (rawArgs.op === 'artifact') {
    const keyErr = checkAllowedControlKeysForOp(presentKeys, 'artifact', CONTROL_ARTIFACT_KEYS);
    if (keyErr) return keyErr;
    if (!isUuidString(rawArgs.task_id)) {
      return invalidInput('dive_control.task_id must be a valid UUID string.');
    }
    if (!isNonBlankString(rawArgs.artifact_id)) {
      return invalidInput('dive_control.artifact_id must be a non-blank string.');
    }
    const offset = rawArgs.offset ?? 0;
    if (!isSafeIntInRange(offset, 0)) {
      return invalidInput('dive_control.offset must be a non-negative safe integer.');
    }
    if (rawArgs.length !== undefined && !isSafeIntInRange(rawArgs.length, 1)) {
      return invalidInput('dive_control.length must be a positive safe integer.');
    }
    return {
      ok: true,
      protocolVersion: 2,
      control: {
        op: 'artifact',
        task_id: rawArgs.task_id.trim(),
        artifact_id: rawArgs.artifact_id.trim(),
        offset,
        ...(rawArgs.length !== undefined ? { length: rawArgs.length } : {}),
      },
    };
  }

  if (rawArgs.op === 'wait') {
    const keyErr = checkAllowedControlKeysForOp(presentKeys, 'wait', CONTROL_WAIT_KEYS);
    if (keyErr) return keyErr;
    if (!Array.isArray(rawArgs.tasks) || rawArgs.tasks.length === 0 || !rawArgs.tasks.every(isUuidString)) {
      return invalidInput('dive_control op="wait" requires a non-empty tasks array of UUID strings.');
    }
    const waitMs = rawArgs.wait_ms ?? 0;
    if (!isSafeIntInRange(waitMs, 0)) {
      return invalidInput('dive_control.wait_ms must be a non-negative safe integer.');
    }
    return {
      ok: true,
      protocolVersion: 2,
      control: {
        op: 'wait',
        tasks: rawArgs.tasks.map((id) => id.trim()),
        wait_ms: waitMs,
      },
    };
  }

  if (rawArgs.op === 'steer') {
    const keyErr = checkAllowedControlKeysForOp(presentKeys, 'steer', CONTROL_STEER_KEYS);
    if (keyErr) return keyErr;
    if (!isUuidString(rawArgs.task_id)) {
      return invalidInput('dive_control.task_id must be a valid UUID string.');
    }
    if (!isNonBlankString(rawArgs.text)) {
      return invalidInput('dive_control op="steer" requires a non-blank text string.');
    }
    let submissionId;
    if (rawArgs.submission_id !== undefined) {
      if (!isUuidString(rawArgs.submission_id)) {
        return invalidInput('dive_control.submission_id must be a valid UUID string.');
      }
      submissionId = rawArgs.submission_id.trim();
    }
    return {
      ok: true,
      protocolVersion: 1,
      control: {
        op: 'steer',
        task_id: rawArgs.task_id.trim(),
        text: rawArgs.text,
        ...(submissionId !== undefined ? { submission_id: submissionId } : {}),
      },
    };
  }

  if (rawArgs.op === 'status') {
    const keyErr = checkAllowedControlKeysForOp(presentKeys, 'status', CONTROL_STATUS_KEYS);
    if (keyErr) return keyErr;
    if (rawArgs.session_id !== undefined && !isUuidString(rawArgs.session_id)) {
      return invalidInput('dive_control.session_id must be a valid UUID string.');
    }
    if (rawArgs.task_id !== undefined && !isUuidString(rawArgs.task_id)) {
      return invalidInput('dive_control.task_id must be a valid UUID string.');
    }
    if (rawArgs.submission_id !== undefined && !isUuidString(rawArgs.submission_id)) {
      return invalidInput('dive_control.submission_id must be a valid UUID string.');
    }
    if (rawArgs.active !== undefined && typeof rawArgs.active !== 'boolean') {
      return invalidInput('dive_control.active must be a boolean.');
    }
    const selectorCount = [
      rawArgs.session_id !== undefined,
      rawArgs.task_id !== undefined,
      rawArgs.submission_id !== undefined,
      rawArgs.active === true,
    ].filter(Boolean).length;
    if (selectorCount === 0) {
      return invalidInput('dive_control op="status" requires one of session_id, task_id, submission_id, or active=true.');
    }
    if (selectorCount > 1) {
      return invalidInput('dive_control op="status" accepts only one selector among session_id, task_id, submission_id, and active=true.');
    }
    if (rawArgs.after_seq !== undefined && !isSafeIntInRange(rawArgs.after_seq, 0)) {
      return invalidInput('dive_control.after_seq must be a non-negative safe integer.');
    }
    if (rawArgs.limit !== undefined && !isSafeIntInRange(rawArgs.limit, 1)) {
      return invalidInput('dive_control.limit must be a positive safe integer.');
    }

    const isV2OnlySelector = rawArgs.session_id !== undefined || rawArgs.submission_id !== undefined || rawArgs.active === true;
    if (isV2OnlySelector) {
      if (rawArgs.after_seq !== undefined) {
        return invalidInput('dive_control.after_seq is only valid with task_id.');
      }
      return {
        ok: true,
        protocolVersion: 2,
        control: {
          op: 'status',
          ...(rawArgs.session_id !== undefined ? { session_id: rawArgs.session_id.trim() } : {}),
          ...(rawArgs.submission_id !== undefined ? { submission_id: rawArgs.submission_id.trim() } : {}),
          ...(rawArgs.active === true ? { active: true } : {}),
          ...(rawArgs.limit !== undefined ? { limit: rawArgs.limit } : {}),
        },
      };
    }

    // task_id selector: after_seq or limit explicitly pins v1; bare {op:"status", task_id} uses 'auto' (v2-first unless tracked/known v1).
    const protocolVersion = (rawArgs.after_seq !== undefined || rawArgs.limit !== undefined) ? 1 : 'auto';
    return {
      ok: true,
      protocolVersion,
      control: {
        op: 'status',
        task_id: rawArgs.task_id.trim(),
        ...(rawArgs.after_seq !== undefined ? { after_seq: rawArgs.after_seq } : { after_seq: 0 }),
        ...(rawArgs.limit !== undefined ? { limit: rawArgs.limit } : {}),
      },
    };
  }

  // op === 'cancel'
  const keyErr = checkAllowedControlKeysForOp(presentKeys, 'cancel', CONTROL_CANCEL_KEYS);
  if (keyErr) return keyErr;
  if (!isUuidString(rawArgs.task_id)) {
    return invalidInput('dive_control.task_id must be a valid UUID string.');
  }
  return {
    ok: true,
    protocolVersion: 'auto',
    control: {
      op: 'cancel',
      task_id: rawArgs.task_id.trim(),
    },
  };
}

export const DIVE_SETTINGS_SCHEMA = {
  schemaVersion: 1,
  schema: {
    type: 'object',
    properties: {
      driverBackend: {
        type: 'string',
        title: 'Local driver backend',
        description: 'Local desktop driver binding: auto (prefers installed cua-kiki-bridge with built-in platform fallback), rust-bridge (require cua-kiki-bridge), or legacy.',
        enum: DRIVER_BACKENDS,
        default: 'auto',
        localizations: {
          'zh-CN': {
            title: '本机驱动后端',
            description: '本机桌面驱动策略：auto（优先探测已安装的 cua-kiki-bridge，未安装时平滑回退内置平台驱动）、rust-bridge（强制直连 Rust 底座）或 legacy。',
          },
        },
      },
      bridgeBinaryPath: {
        type: 'string',
        title: 'cua-kiki-bridge binary path',
        description: 'Optional explicit path to the cua-kiki-bridge executable (advanced; auto-detected from PATH, ~/.kikidive/bin, or ~/.cargo/bin when empty).',
        default: '',
        advanced: true,
        localizations: {
          'zh-CN': {
            title: 'cua-kiki-bridge 可执行文件路径',
            description: '可选的 cua-kiki-bridge 二进制路径（留空时自动探测 PATH、~/.kikidive/bin 与 ~/.cargo/bin）。',
          },
        },
      },
      cliBinaryPath: {
        type: 'string',
        title: 'kikidive / rust-cua CLI binary path',
        description: 'Optional explicit path to the kikidive or rust-cua executable used by dive_run (advanced; auto-detected from PATH or ~/.kikidive/bin when empty).',
        default: '',
        advanced: true,
        localizations: {
          'zh-CN': {
            title: 'kikidive / rust-cua CLI 路径',
            description: '可选的 kikidive 或 rust-cua 二进制路径，供 dive_run 长链路视觉任务调用（留空时自动探测 PATH 与 ~/.kikidive/bin）。',
          },
        },
      },
      defaultMaxWidth: {
        type: 'number',
        title: 'Default maximum capture width',
        description: 'Default screenshot width limit in pixels (clamped to integer 640..3840).',
        default: 1280,
        localizations: {
          'zh-CN': {
            title: '默认最大截图宽度',
            description: '默认截图缩放上限像素宽度（整数范围 640..3840）。',
          },
        },
      },
      operationMode: {
        type: 'string',
        title: 'Operation mode',
        description: 'User-first coexistence mode: preferred, background_strict, foreground, or isolated.',
        enum: OPERATION_MODES,
        default: 'preferred',
        localizations: {
          'zh-CN': {
            title: '操作方式',
            description: '人机共存操作方式：优先不打扰、仅后台不打扰、前台共用或独立席位。',
          },
        },
      },
      autoYield: {
        type: 'boolean',
        title: 'Auto-yield on physical mouse movement',
        description: 'When enabled, moving the physical mouse beyond takeoverThresholdPx automatically engages Human Takeover. Disabled by default.',
        default: false,
        localizations: {
          'zh-CN': {
            title: '物理鼠标移动自动让行',
            description: '开启后，物理鼠标移动超过阈值（takeoverThresholdPx）时自动进入人工接管；默认关闭，关闭时普通鼠标移动绝不暂停或撤权。',
          },
        },
      },
      takeoverThresholdPx: {
        type: 'number',
        title: 'Human takeover mouse threshold (px)',
        description: 'Physical mouse displacement in pixels that engages auto-yield when autoYield is true (explicit 0 disables deadband filtering while keeping autoYield active; omitted defaults to 48; inactive when autoYield is false).',
        default: 48,
        localizations: {
          'zh-CN': {
            title: '人工接管鼠标位移阈值 (px)',
            description: '仅在自动让行开启时生效的物理鼠标位移阈值；显式填 0 关闭死区过滤但保持自动让行开启，缺省回退 48 px，关闭自动让行时不触发。',
          },
        },
      },
    },
  },
};

function parseOptionalBoolean(value) {
  if (value === true || value === 'true') return true;
  if (value === false || value === 'false') return false;
  return undefined;
}

export function normalizeDiveSettings(raw = {}) {
  const src = raw && typeof raw === 'object' ? raw : {};
  const rawMaxW = Number(src.defaultMaxWidth);
  const defaultMaxWidth = Number.isFinite(rawMaxW)
    ? Math.min(3840, Math.max(640, Math.round(rawMaxW)))
    : 1280;

  const hasExplicitTakeoverThreshold = src.takeoverThresholdPx !== undefined
    && src.takeoverThresholdPx !== null
    && src.takeoverThresholdPx !== '';
  const hasExplicitDeadband = src.deadbandPx !== undefined
    && src.deadbandPx !== null
    && src.deadbandPx !== '';
  const rawThreshold = hasExplicitTakeoverThreshold
    ? Number(src.takeoverThresholdPx)
    : (hasExplicitDeadband ? Number(src.deadbandPx) : NaN);
  const hasValidExplicitThreshold = (hasExplicitTakeoverThreshold || hasExplicitDeadband) && Number.isFinite(rawThreshold);
  const configuredThreshold = hasValidExplicitThreshold
    ? Math.min(2000, Math.max(0, Math.round(rawThreshold)))
    : 0;
  const explicitAutoYield = parseOptionalBoolean(src.autoYield);
  let autoYield = false;
  if (explicitAutoYield === true) {
    autoYield = true;
  } else if (explicitAutoYield === false) {
    autoYield = false;
  } else if (
    configuredThreshold > 0
    && (configuredThreshold !== DEFAULT_AUTO_YIELD_THRESHOLD_PX || (!hasExplicitTakeoverThreshold && hasExplicitDeadband))
  ) {
    autoYield = true;
  }
  const effectiveTakeoverThresholdPx = autoYield
    ? (hasValidExplicitThreshold ? configuredThreshold : DEFAULT_AUTO_YIELD_THRESHOLD_PX)
    : 0;
  const takeoverThresholdPx = effectiveTakeoverThresholdPx;

  const operationMode = typeof src.operationMode === 'string' && OPERATION_MODES.includes(src.operationMode)
    ? src.operationMode
    : 'preferred';
  const rawBackend = typeof src.driverBackend === 'string'
    ? src.driverBackend
    : (typeof src.localDriverBackend === 'string' ? src.localDriverBackend : '');
  const driverBackend = DRIVER_BACKENDS.includes(rawBackend) ? rawBackend : 'auto';
  const bridgeBinaryPath = typeof src.bridgeBinaryPath === 'string' && src.bridgeBinaryPath.trim()
    ? src.bridgeBinaryPath.trim()
    : '';
  const cliBinaryPath = typeof src.cliBinaryPath === 'string' && src.cliBinaryPath.trim()
    ? src.cliBinaryPath.trim()
    : '';
  const parseOptionalNonNegativeMs = (val) => {
    if (val === undefined || val === null || val === '') return undefined;
    const num = Number(val);
    return Number.isFinite(num) && num >= 0 ? Math.round(num) : undefined;
  };
  const parseOptionalPositiveMs = (val) => {
    if (val === undefined || val === null || val === '') return undefined;
    const num = Number(val);
    return Number.isFinite(num) && num > 0 ? Math.round(num) : undefined;
  };
  const operatorMcpIdleTimeoutMs = parseOptionalNonNegativeMs(src.operatorMcpIdleTimeoutMs);
  const operatorMcpBootTimeoutMs = parseOptionalPositiveMs(src.operatorMcpBootTimeoutMs);
  const operatorMcpRpcTimeoutMs = parseOptionalPositiveMs(src.operatorMcpRpcTimeoutMs);
  const operatorMcpShutdownGraceMs = parseOptionalNonNegativeMs(src.operatorMcpShutdownGraceMs);
  const cliTargetsTimeoutMs = parseOptionalNonNegativeMs(src.cliTargetsTimeoutMs);

  return {
    driverBackend,
    bridgeBinaryPath,
    cliBinaryPath,
    defaultMaxWidth,
    operationMode,
    autoYield,
    takeoverThresholdPx,
    effectiveTakeoverThresholdPx,
    ...(operatorMcpIdleTimeoutMs !== undefined ? { operatorMcpIdleTimeoutMs } : {}),
    ...(operatorMcpBootTimeoutMs !== undefined ? { operatorMcpBootTimeoutMs } : {}),
    ...(operatorMcpRpcTimeoutMs !== undefined ? { operatorMcpRpcTimeoutMs } : {}),
    ...(operatorMcpShutdownGraceMs !== undefined ? { operatorMcpShutdownGraceMs } : {}),
    ...(cliTargetsTimeoutMs !== undefined ? { cliTargetsTimeoutMs } : {}),
  };
}

export const DIVE_TARGET_ACTIONS = [
  'list',
  'refresh',
  'select',
  'takeover',
  'pair',
  'connect',
  'disconnect',
  'reconnect',
  'forget',
  'bind',
  'open_client',
];

export const DIVE_ACT_KINDS = [
  'click',
  'move',
  'mouse_down',
  'mouse_up',
  'drag',
  'scroll',
  'type',
  'key',
  'hold_key',
  'wait',
  'clipboard_get',
  'clipboard_set',
  'long_press',
  'wake',
  'sleep',
  'ime',
  'launch',
  'open_url',
  'shell',
  'rotate',
  'shade',
  'appearance',
];

export const DIVE_WINDOW_ACTIONS = ['list', 'focus', 'restore', 'rescue'];

/**
 * Resolve effective soft-takeover override behavior while strictly preserving
 * the distinction between omitted (`undefined`), explicit `false`, and explicit `true`.
 *
 * - Manual locks and latched emergency stops are NEVER overridden.
 * - Soft Android touch takeovers default to `lastActorWins` (reclaimed when omitted or true),
 *   and yield when `overrideHumanTakeover` is explicitly `false`.
 */
export function resolveOverrideHumanTakeoverPolicy(rawOverride, {
  isPhoneTarget = false,
  takeoverKind = 'manual_lock',
  emergencyLatched = false,
} = {}) {
  const explicit = typeof rawOverride === 'boolean' ? rawOverride : undefined;
  if (emergencyLatched) {
    return { explicit, effective: false, reason: 'emergency_latched' };
  }
  if (takeoverKind === 'manual_lock' || takeoverKind === 'agent_pause') {
    return { explicit, effective: false, reason: takeoverKind };
  }
  if (isPhoneTarget && takeoverKind === 'soft') {
    if (explicit === false) {
      return { explicit, effective: false, reason: 'explicit_defer' };
    }
    return { explicit, effective: true, reason: explicit === true ? 'explicit_reclaim' : 'default_last_actor_wins' };
  }
  return { explicit, effective: false, reason: 'non_soft_or_non_phone' };
}

const coordinateModeProperty = {
  type: 'string',
  enum: COORDINATE_MODES,
  default: 'normalized_1000',
  description: 'Coordinate space: normalized_1000 (default), normalized_01, target_pixels, or image_pixels.',
};

const actionItemSchema = {
  type: 'object',
  properties: {
    kind: {
      type: 'string',
      enum: DIVE_ACT_KINDS,
      description: 'Action kind (double-click: count=2; right-click: button="right"; phone/device via value/box/argv).',
    },
    x: { type: 'number' },
    y: { type: 'number' },
    startX: { type: 'number' },
    startY: { type: 'number' },
    endX: { type: 'number' },
    endY: { type: 'number' },
    box: {
      type: 'array',
      items: { type: 'number' },
      minItems: 4,
      maxItems: 4,
      description: '[x, y, width, height] in coordinateMode.',
    },
    button: { type: 'string', enum: ['left', 'right', 'middle'] },
    count: { type: 'integer', minimum: 1, maximum: 3 },
    modifiers: { type: 'array', items: { type: 'string' } },
    deltaX: { type: 'number' },
    deltaY: { type: 'number' },
    text: { type: 'string' },
    submit: { type: 'boolean' },
    mode: { type: 'string', enum: ['auto', 'unicode', 'clipboard'] },
    key: { type: 'string' },
    keys: { type: 'array', items: { type: 'string' } },
    durationMs: { type: 'integer', minimum: 0, maximum: 10000 },
    value: { type: 'string' },
    argv: { type: 'array', minItems: 1, items: { type: 'string' } },
    root: { type: 'boolean' },
    raw: { type: 'boolean' },
    label: { type: 'string' },
  },
  required: ['kind'],
  additionalProperties: false,
};

export const definitions = [
  {
    schemaVersion: 1,
    name: 'dive_targets',
    description: 'Snapshot, refresh, select, manage device lifecycle (pair/connect/disconnect/reconnect/forget/bind/open_client), or toggle takeover across local displays/windows, Android phones, and remote desktops (uu-device:*, uu:*, pve:*, vnc:*, v42:*). Selected targetId persists and never silently falls back to local:primary when offline.',
    parameters: {
      type: 'object',
      properties: {
        action: {
          type: 'string',
          enum: DIVE_TARGET_ACTIONS,
          default: 'list',
          description: 'list returns L0 snapshot; refresh probes sources; select persists targetId; lifecycle ops manage connections; takeover pauses or releases agent pause.',
        },
        targetId: {
          type: 'string',
          description: 'Canonical target key (local:primary, local:monitor-N, local:window:<hwnd>, phone:<serial>, uu-device:<id>, uu:<hwnd>, pve:<ssh>:<vmid>, vnc:<host>:<port>, v42:<computer>:desktop).',
        },
        takeoverActive: {
          type: 'boolean',
          description: 'For takeover: true sets agent pause; false releases agent pause (human locks release from Dive Preview).',
        },
        reason: { type: 'string', description: 'Short note recorded with takeover or lifecycle calls.' },
        address: { type: 'string', description: 'Endpoint address for wireless pair/connect.' },
        sshHost: { type: 'string', description: 'SSH host alias for tunneled VNC routes.' },
        credentialRef: { type: 'string', description: 'One-time host-issued reference for transient credentials (never raw secrets).' },
        sessionId: { type: 'string', description: 'Enumerated live window/session instance reference for bind.' },
        requestId: { type: 'string', description: 'Caller idempotency call ID for deduplication.' },
      },
      required: [],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    disclosure: 'inline',
  },
  {
    schemaVersion: 1,
    name: 'dive_observe',
    description: 'Capture a single frame, pointer/foreground/power metadata, screenshotId geometry guard, and optional bounded accessibility controls from the selected or specified target, with optional native zoom crop and grid/som overlay.',
    parameters: {
      type: 'object',
      properties: {
        targetId: { type: 'string', description: 'Optional canonical target key; defaults to selected target.' },
        maxWidth: { type: 'integer', minimum: 240, maximum: 3840, default: 1280 },
        maxHeight: { type: 'integer', minimum: 240, maximum: 3840, default: 900 },
        zoom: {
          type: 'object',
          description: 'Native crop region in coordinateMode before downscaling.',
          properties: {
            x: { type: 'number' },
            y: { type: 'number' },
            width: { type: 'number' },
            height: { type: 'number' },
          },
          required: ['x', 'y', 'width', 'height'],
          additionalProperties: false,
        },
        coordinateMode: coordinateModeProperty,
        overlay: { type: 'string', enum: ['none', 'grid', 'som'], default: 'none' },
        includeAccessibility: {
          type: 'boolean',
          default: false,
          description: 'Explicitly request bounded accessibility controls (never enabled implicitly; forbidden on Tier S vision-only targets).',
        },
        format: { type: 'string', enum: ['png', 'jpeg'] },
        quality: { type: 'integer', minimum: 1, maximum: 100 },
        maxAccessibilityNodes: { type: 'integer', minimum: 1, maximum: 256 },
        maxAccessibilityDepth: { type: 'integer', minimum: 1, maximum: 32 },
      },
      required: [],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    concurrencySafe: true,
    disclosure: 'inline',
  },
  {
    schemaVersion: 1,
    name: 'dive_act',
    description: 'Execute 1..16 ordered deterministic micro-actions on one bound device target under physical input-domain arbitration, screenshotId geometry guard, and optional post-action observation.',
    parameters: {
      type: 'object',
      properties: {
        targetId: { type: 'string', description: 'Optional canonical target key; defaults to selected target.' },
        coordinateMode: coordinateModeProperty,
        zoomRelative: {
          type: 'boolean',
          default: false,
          description: 'Map coordinates relative to the most recent zoomed dive_observe cropBounds.',
        },
        screenshotId: {
          anyOf: [{ type: 'string' }, { type: 'integer' }],
          description: 'Geometry guard matching latest observationId/screenshotId; rejects with stale_observation on mismatch.',
        },
        observationId: {
          anyOf: [{ type: 'integer' }, { type: 'string' }],
          description: 'Alias for screenshotId geometry guard.',
        },
        actions: {
          type: 'array',
          minItems: 1,
          maxItems: 16,
          items: actionItemSchema,
          description: 'Ordered batch of 1..16 deterministic actions.',
        },
        observeAfter: {
          type: 'boolean',
          default: true,
          description: 'Capture post-action frame after settleMs.',
        },
        settleMs: {
          type: 'integer',
          minimum: 0,
          maximum: 5000,
          description: 'Delay (ms) before post-action observation (0 for passive local batches; 180 default for mutating/remote).',
        },
        overrideHumanTakeover: {
          type: 'boolean',
          description: 'When omitted or true on Android, may reclaim soft touch takeover; explicit false yields. Never overrides manual locks or emergency stop.',
        },
        requestId: {
          type: 'string',
          description: 'Caller idempotency call ID; prevents replay of unknown/executed writes.',
        },
      },
      required: ['actions'],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    disclosure: 'inline',
  },
  {
    schemaVersion: 1,
    name: 'dive_windows',
    description: 'List visible desktop windows or focus, restore, or rescue a specific local, UU, or V42 desktop window (optionally pinning local:window:<hwnd>).',
    parameters: {
      type: 'object',
      properties: {
        action: {
          type: 'string',
          enum: DIVE_WINDOW_ACTIONS,
          default: 'list',
          description: 'Window operation: list, focus, restore, or rescue (off-screen recovery).',
        },
        targetId: { type: 'string', description: 'Optional remote desktop target key (uu-device:*, uu:*, v42:*).' },
        hwnd: { type: 'string', description: 'Target window handle for focus/restore/rescue.' },
        windowId: { type: 'string', description: 'Alias for hwnd / cross-platform window identifier.' },
        query: { type: 'string', description: 'Case-insensitive substring filter on title or process name.' },
        pinTarget: { type: 'boolean', default: false, description: 'Pin local:window:<hwnd> into dive_targets.' },
      },
      required: [],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    disclosure: 'deferred',
  },
  {
    schemaVersion: 1,
    name: 'dive_run',
    description: 'Run or continue a bounded Operator task sharing the same physical device write arbiter. Call dive_control({op:"discover"}) first; pass {contract}, {session_id, message, delivery_mode?, reply_to?}, {handoff_from, contract}, or legacy {prompt}.',
    parameters: {
      type: 'object',
      additionalProperties: false,
      properties: {
        session_id: { type: 'string', format: 'uuid' },
        submission_id: { type: 'string', format: 'uuid' },
        message: { type: 'string', minLength: 1 },
        delivery_mode: { type: 'string', enum: OPERATOR_DELIVERY_MODES, default: 'queue' },
        expected_task_id: { type: 'string', format: 'uuid' },
        reply_to: { type: 'string' },
        handoff_from: { type: 'string', format: 'uuid' },
        contract: OPERATOR_TASK_CONTRACT_SCHEMA,
        detach: { type: 'boolean', default: false },
        taskId: { type: 'string', format: 'uuid' },
        configPath: { type: 'string' },
        prompt: { type: 'string' },
        headless: { type: 'boolean', default: true },
        reasoningEffort: { type: 'string', enum: REASONING_EFFORTS },
        timeoutMs: { type: 'integer', minimum: 1000, maximum: 600000, default: 180000 },
        observeAfter: { type: 'boolean', default: true },
        targetId: { type: 'string' },
      },
      oneOf: [
        { required: ['contract'] },
        { required: ['session_id', 'message'] },
        { required: ['prompt'] },
      ],
      not: {
        anyOf: [
          { required: ['contract', 'message'] },
          { required: ['session_id', 'handoff_from'] },
          { required: ['contract', 'prompt'] },
          { required: ['message', 'prompt'] },
        ],
      },
    },
    accesses: [{ kind: 'all' }],
    disclosure: 'deferred',
  },
  {
    schemaVersion: 1,
    name: 'dive_control',
    description: 'Discover capabilities and topic docs (summary|models|targets|tools|schema), or inspect/wait/cancel Operator tasks and read chunked artifacts.',
    parameters: OPERATOR_CONTROL_SCHEMA,
    accesses: [{ kind: 'all' }],
    disclosure: 'deferred',
  },
];
