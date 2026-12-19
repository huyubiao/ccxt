import { tradingModeLabels, type Trade } from "./trading-types";

const binanceFailureReasons: Record<string, string> = {
  "-1000": "币安处理请求时发生内部错误",
  "-1001": "币安服务连接中断",
  "-1002": "当前密钥没有该操作的权限",
  "-1003": "请求过于频繁，币安已限制访问",
  "-1006": "币安返回异常，操作结果尚未确认",
  "-1007": "币安处理超时，操作结果尚未确认",
  "-1008": "币安服务繁忙，暂时限制请求",
  "-1015": "下单频率超过币安限制",
  "-1021": "请求时间与币安服务器不同步，或请求已超过有效时限",
  "-1022": "请求签名无效，请核对 API 密钥和签名配置",
  "-1100": "请求参数含有不允许的字符",
  "-1102": "必填参数缺失或格式错误",
  "-1111": "价格或数量的小数位数超过合约限制",
  "-1116": "订单类型无效",
  "-1117": "买卖方向无效",
  "-1121": "当前下单环境不接受这个合约，模拟盘和实盘开放的合约可能不同",
  "-1122": "这个合约当前的交易状态不允许下单",
  "-1130": "请求参数值无效",
  "-2010": "币安拒绝了新订单，请查看原始错误",
  "-2011": "币安拒绝撤单，请核对订单是否已成交或撤销",
  "-2013": "币安未找到该订单，请核对账号、合约和订单号",
  "-2014": "API Key 格式不正确",
  "-2015": "币安拒绝了 API 密钥、IP 地址或交易权限",
  "-2017": "API 密钥已锁定",
  "-2018": "账户余额不足",
  "-2019": "可用保证金不足",
  "-2020": "当前订单无法成交",
  "-2021": "提交时已经满足订单的触发条件，币安拒绝挂单",
  "-2022": "币安拒绝了只减仓订单，可能与现有挂单冲突",
  "-2023": "账户正在强制平仓",
  "-2024": "可平仓数量不足",
  "-2025": "未成交挂单数量已达上限",
  "-2027": "仓位超过当前杠杆允许的上限",
  "-4002": "价格高于合约最高限价",
  "-4004": "下单数量低于合约最小数量",
  "-4005": "下单数量超过合约最大数量",
  "-4013": "价格低于合约最低限价",
  "-4014": "下单价格不符合合约的最小价格变动单位",
  "-4016": "下单价格高于币安允许的价格上限",
  "-4022": "当前合约状态不允许交易",
  "-4023": "下单数量不符合合约的数量步长",
  "-4024": "下单价格低于币安允许的价格下限",
  "-4028": "杠杆倍数无效或与当前设置重复",
  "-4045": "止盈止损挂单数已达上限",
  "-4047": "仍有未成交挂单，无法切换保证金模式",
  "-4048": "仍有持仓，无法切换保证金模式",
  "-4050": "全仓可用余额不足",
  "-4051": "逐仓可用余额不足",
  "-4061": "订单指定的持仓方向与币安账户的持仓模式不匹配",
  "-4062": "只减仓设置与订单参数冲突",
  "-4067": "仍有未成交挂单，无法切换持仓模式",
  "-4068": "仍有持仓，无法切换持仓模式",
  "-4088": "账户没有下单权限",
  "-4105": "该合约目前只允许减仓",
  "-4109": "币安账户尚未激活",
  "-4116": "客户端订单号重复，请先核对原订单",
  "-4131": "对手方最优价超出币安允许的价格范围，市价单被拒",
  "-4141": "该合约已停止交易",
  "-4142": "提交时已经满足订单的触发条件，币安拒绝挂单",
  "-4164": "订单金额低于币安要求的最小名义价值",
};

const exchangeFailureReasons = new Map([
  ["InvalidOrder", "订单参数无效，请核对价格、数量和订单类型"],
  ["OrderNotFound", "币安没有查到该订单，请核对订单状态"],
  ["PermissionDenied", "当前账号没有该操作的权限"],
  ["AccountSuspended", "币安账户已暂停使用"],
  ["BadRequest", "请求参数不符合币安接口要求"],
  ["ArgumentsRequired", "请求缺少必要参数"],
  ["InvalidNonce", "请求时间或序号无效，请检查系统时钟"],
  ["OperationFailed", "币安请求未能完成，请核对操作结果"],
  ["ExchangeError", "币安返回异常，未提供具体原因"],
  ["DDoSProtection", "币安暂时限制了当前网络的访问"],
  ["NotSupported", "当前交易环境不支持此操作"],
  ["AuthenticationError", "币安账户验证失败"],
  ["BadSymbol", "当前下单环境无法识别该合约"],
  ["ExchangeNotAvailable", "币安接口暂时不可用"],
  ["InsufficientFunds", "账户可用资金不足"],
  ["NetworkError", "与币安接口通信失败"],
  ["RateLimitExceeded", "请求频率超过币安限制"],
  ["RequestTimeout", "币安接口未在请求时限内返回"],
]);

type ErrorContext = {
  mode?: Trade["mode"];
  protection?: boolean;
  limitPrice?: number | null;
  opening?: boolean;
};

const skippedEntries = new Map([
  ["首报告警已超过开仓时限，已跳过首单。", "已超过首单提交时限"],
  ["本轮告警已结束或行情连接已中断，已跳过首单。", "本轮告警已结束或行情连接已中断"],
  ["最新成交价已回到原始参考价或以下，跳过首单。", "最新成交价已回落至参考价或更低"],
  ["标记价已跌到本批初始止损价，跳过下单。", "标记价已触及初始止损价"],
]);

const guidance = new Map([
  ["-2015", "核对密钥所属环境、合约交易权限和 IP 白名单。"],
  ["-2019", "查看可用保证金、持仓和挂单占用。"],
  ["-1021", "检查本机时间同步和网络延迟。"],
  ["-4061", "核对币安持仓模式与订单的多空方向。"],
  ["-4140", "查看当前交易环境的合约状态，确认是否允许开仓。"],
  ["-4164", "核对合约最低下单金额和本次预算。"],
]);

// Only explicit pre-submission checks can prove that no order was sent.
export function describeTradingError(error: string, { mode, protection = false, limitPrice, opening = false }: ErrorContext = {}) {
  const separator = error.lastIndexOf("：");
  const prefix = error.slice(0, separator + 1);
  const detail = error.slice(separator + 1).trim();
  const environment = mode && mode !== "off" ? `币安${tradingModeLabels[mode]}` : "当前交易环境";
  const timeout = error.match(/^开仓超时：价格触发后 (\d+) 秒内未能提交订单。$/);
  const limit = detail.match(/^进行中的交易已达上限 (\d+) 笔/);
  const missing = detail.match(/^交易客户端中找不到 (.+)。$/);
  // Match both historical first orders and the current score-gated orders.
  const entryDetail = detail.replace("跳过补仓。", "跳过首单。");
  const scored = entryDetail !== detail;
  let skip = skippedEntries.get(entryDetail);
  if (entryDetail === "无法核对最新成交价，跳过首单。" || entryDetail === "未取得有效的最新成交价，已跳过首单。") {
    skip = `${environment}没有返回有效的最新成交价。可能是合约未开放交易、暂无成交，或接口返回的价格为空、小于等于 0 或格式异常。`;
  } else if (entryDetail === "合约列表显示该合约尚未开放交易，未取得最新成交价，已跳过首单。") {
    skip = `${environment}合约尚未开放交易，暂无最新成交价`;
  }
  if (opening && limit) skip = `进行中的交易已达 ${limit[1]} 笔上限`;
  if (opening && missing) skip = `${environment}的合约列表中没有 ${missing[1]}`;
  if (timeout) skip = `信号触发后 ${timeout[1]} 秒内未能提交首单`;
  if (skip && (scored || timeout || prefix === "开仓失败：" || (opening && !prefix))) {
    return { message: scored ? skip.replace("首单", "补仓") : skip, skipped: true, hint: (scored ? "补仓单" : "首单") + "未提交到币安。" +
      (detail.includes("取得") || detail.includes("核对") ? "请查看该环境下的合约状态和最近成交。" : "") };
  }

  const match = detail.match(/(?:[（(](-\d+)[）)]|^(-\d+))$/);
  const code = match?.[1] ?? match?.[2];
  let reason: string | undefined;
  if (code === "-4140" || (!code && /^invalid symbol status for opening position\.?$/i.test(detail))) {
    reason = `${environment}${mode && mode !== "off" ? "当前" : ""}不允许该合约开新仓`;
  } else if (protection && (code === "-2021" || code === "-4142")) {
    reason = "提交时标记价已满足触发条件，币安拒绝挂单";
  } else if (code === "-4016" || code === "-4024") {
    const bound = detail.match(/(?:higher|lower) than\s+(\d+(?:\.\d+)?(?:e[+-]?\d+)?)/i)?.[1];
    const price = limitPrice != null && limitPrice > 0 ? `限价 ${limitPrice}` : "下单价格";
    reason = bound ? `${price} ${code === "-4016" ? "高于币安上限" : "低于币安下限"} ${bound}` : binanceFailureReasons[code];
  } else if (limit) {
    reason = `进行中的交易已达 ${limit[1]} 笔上限`;
  } else if (missing) {
    reason = `${environment}的合约列表中没有 ${missing[1]}`;
  } else if (code) {
    reason = binanceFailureReasons[code] ?? `币安返回错误码 ${code}，具体原因待核对`;
  } else {
    reason = exchangeFailureReasons.get(detail);
    if (!reason && /^[A-Za-z][A-Za-z]+(?:Error|Exception)$/.test(detail)) {
      reason = `交易接口异常（${detail}），请核对订单与账户状态`;
    }
  }
  const uncertain = /待(币安)?核对|结果未知/.test(error) || code === "-1006" || code === "-1007";
  const hint = uncertain ? "请先在币安核对订单和持仓，避免重复下单。" : code ? guidance.get(code) : undefined;
  return { message: reason ? prefix + reason : error, skipped: false, hint };
}

export function formatTradingError(error: string, context?: ErrorContext): string {
  return describeTradingError(error, context).message;
}
