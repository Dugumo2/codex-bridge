import type { UpstreamError } from "../contracts";

/** 订阅共享额度用完时上游返回的正文：没有状态码，broker 靠 error.code 归类。 */
export const sharingLimitBody = '{"type":"error","status":400,"error":{"message":"limit reached","type":"invalid_request_error","param":null,"code":"subscription_sharing_usage_limit_exceeded"}}';
export function sharingLimitError(): UpstreamError {
  return upstreamError({ category: "subscriptionSharingUsageLimit", httpStatusCode: null, codexErrorInfo: "other",
    message: sharingLimitBody, additionalDetails: null, willRetry: false });
}
/** 完整遵循固定契约的 broker 诊断夹具，不依赖产品侧实现。 */
export function upstreamError(patch: Partial<UpstreamError> = {}): UpstreamError {
  return { threadId: "thread-test", turnId: "turn-test", source: "errorNotification", category: "authentication",
    httpStatusCode: 401, codexErrorInfo: { responseStreamDisconnected: { httpStatusCode: 401 } },
    message: "Reconnecting... 1/5", additionalDetails: "认证已过期", truncated: false, willRetry: true,
    firstSeenAt: 1000, lastSeenAt: 2000, count: 3, ...patch };
}
