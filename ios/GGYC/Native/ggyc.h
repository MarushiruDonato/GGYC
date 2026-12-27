// 移动端主控核心的 C 接口，实现在 android/native/src/c_bridge.rs。
#ifndef GGYC_H
#define GGYC_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

// 返回的字符串都是 UTF-8 的 JSON，用 ggyc_free 释放。出错时含 error 字段。
char *_Nonnull ggyc_init(const char *_Nonnull path, const char *_Nullable logs);
char *_Nonnull ggyc_call(const char *_Nonnull request);
// 取任务的下一个事件，最多阻塞 250 毫秒，没有事件时返回 {}。
char *_Nonnull ggyc_next(int64_t id);
void ggyc_free(char *_Nullable raw);

// kind：1 移动，2 鼠标键，3 滚轮，4 按键，5 全部松开。
bool ggyc_input(int64_t id, int32_t kind, int32_t a, int32_t b);
void ggyc_decoded(int64_t id, int64_t frame, int64_t capture_us, int64_t elapsed_us);

// 返回字节数；0 超时，-1 会话已关闭，-2 缓冲区太小（这一包已丢弃）。
// 画面的 meta 共 6 项：编码（0 AVC / 1 HEVC）、序号、采集时间、关键帧、画面代次、档位高度。
// 声音按序给出，timeout_ms 填声卡还能撑多久，到时缺的包换成一段让解码器补的声音。
// 声音的 meta：2（Opus）、序号、声卡余量要比平时多留的毫秒数、是不是补的。
int32_t ggyc_read(int64_t id, bool audio, uint8_t *_Nonnull buffer, size_t capacity, int64_t *_Nonnull meta, int32_t timeout_ms);

#endif
