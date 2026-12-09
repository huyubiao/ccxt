export const MAX_TEST_NOTIFICATION_LENGTH = 500;
export type StrategyNotificationEvent = { kind: "test"; text?: string };
export type NotificationConfigStatus = "ready" | "paused" | "unconfigured" | "invalid" | "config-unavailable";
export type NotificationDelivery = Exclude<NotificationConfigStatus, "ready"> | "sent" | "duplicate" | "rate-limited" | "failed";
