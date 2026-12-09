import { tradingModeLabels, type Trade } from "./trading-types";

const binanceFailureReasons: Record<string, string> = {
  "-1021": "请求时间与币安服务器不同步，或请求已超过有效时限",
  "-1121": "当前下单环境不接受这个合约，模拟盘和实盘开放的合约可能不同",
  "-1122": "这个合约当前的交易状态不允许下单",
  "-2015": "币安拒绝了 API 密钥、IP 地址或交易权限",
  "-2018": "账户余额不足",
  "-2019": "可用保证金不足",
  "-2021": "提交时已经满足订单的触发条件，币安拒绝挂单",
  "-2022": "币安拒绝了只减仓订单，可能与现有挂单冲突",
  "-4061": "订单指定的持仓方向与币安账户的持仓模式不匹配",
  "-4105": "该合约目前只允许减仓",
  "-4131": "对手方最优价超出币安允许的价格范围，市价单被拒",
  "-4141": "该合约已停止交易",
  "-4142": "提交时已经满足订单的触发条件，币安拒绝挂单",
  "-4164": "订单金额低于币安要求的最小名义价值",
};

const exchangeFailureReasons = new Map([
  ["AuthenticationError", "币安账户验证失败"],
  ["BadSymbol", "当前下单环境无法识别该合约"],
  ["ExchangeNotAvailable", "币安接口暂时不可用"],
  ["InsufficientFunds", "账户可用资金不足"],
  ["NetworkError", "与币安接口通信失败"],
  ["RateLimitExceeded", "请求频率超过币安限制"],
  ["RequestTimeout", "币安接口未在请求时限内返回"],
]);

export function formatTradingError(error: string, { mode, protection = false }: {
  mode?: Trade["mode"];
  protection?: boolean;
} = {}): string {
  const separator = error.lastIndexOf("：");
  const detail = error.slice(separator + 1).trim();
  const match = detail.match(/(?:[（(](-\d+)[）)]|^(-\d+))$/);
  const code = match?.[1] ?? match?.[2];
  let reason: string | undefined;
  if (code === "-4140" || (!code && /^invalid symbol status for opening position\.?$/i.test(detail))) {
    const environment = mode ? `币安${tradingModeLabels[mode]}当前` : "当前交易环境";
    reason = `${environment}不允许该合约开新仓`;
  } else if (protection && (code === "-2021" || code === "-4142")) {
    reason = "提交时标记价已满足触发条件，币安拒绝挂单";
  } else if (code) {
    reason = binanceFailureReasons[code] ?? `币安返回错误码 ${code}，具体原因待核对`;
  } else {
    reason = exchangeFailureReasons.get(detail);
  }
  return reason ? error.slice(0, separator + 1) + reason : error;
}
