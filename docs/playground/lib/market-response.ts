/** A lost reply does not mean a position change failed. */
export function marketRequestError(error: unknown, action: string, positionChange = false): string {
  const message = error instanceof Error ? error.message.trim() : "";
  const timeout = error instanceof Error && error.name === "TimeoutError";
  const disconnected = /^(Failed to fetch|Load failed|NetworkError when attempting to fetch resource\.?)$/i.test(message);
  const unavailable = message === "Rust 行情服务暂时不可用。";
  if (timeout || disconnected || unavailable || !message) {
    const reason = timeout ? "请求超时" : unavailable ? "本地行情服务不可用" : disconnected ? "无法连接本地服务" : "未收到有效回复";
    return `${action}：${reason}。` + (positionChange
      ? "操作结果未确认，请先核对币安订单和持仓，避免重复提交。"
      : "请检查 Playground 服务和网络连接。");
  }
  return message.startsWith(action) ? message : `${action}：${message}`;
}

export async function readMarketResponse<T>(response: Response, fallback: string): Promise<T> {
  const contentType = response.headers.get("content-type")?.split(";", 1)[0].trim().toLowerCase() ?? "";
  const isJson = contentType === "application/json" || contentType.endsWith("+json");
  if (!isJson) throw new Error(fallback);

  const body: unknown = await response.json().catch(() => { throw new Error(fallback); });
  if (!response.ok) {
    const message = body && typeof body === "object" && "error" in body && typeof body.error === "string" ? body.error : fallback;
    throw new Error(message);
  }
  if (!body || typeof body !== "object" || Array.isArray(body)) throw new Error(fallback);
  return body as T;
}
