/*
 * Minimal stderr logging shim for the Silver bring-up image.
 *
 * Android code logs through liblog, which sends records to logd over a
 * socket. There is no init and no logd here, so ALOGE/LOG_ALWAYS_FATAL
 * messages vanish and a failure looks like a silent exit. This preload
 * answers the exported logging entry points and writes them to fd 2
 * (the console), keeping the original text visible.
 *
 * Freestanding except for write(2) and vsnprintf(3), which resolve from the
 * bionic libc that the host process already loaded.
 */
typedef unsigned long size_t;
typedef __builtin_va_list va_list;

extern long write(int fd, const void *buffer, size_t count);
extern int vsnprintf(char *out, size_t size, const char *format, va_list args);

static size_t text_len(const char *text) {
    size_t n = 0;
    if (text == 0) return 0;
    while (text[n] != 0) n++;
    return n;
}

static void emit(const char *tag, const char *message) {
    write(2, "log: ", 5);
    if (tag != 0) {
        write(2, tag, text_len(tag));
        write(2, ": ", 2);
    }
    write(2, message, text_len(message));
    write(2, "\n", 1);
}

static void emit_format(const char *tag, const char *format, va_list args) {
    char message[768];
    int written = vsnprintf(message, sizeof message, format, args);
    if (written < 0) return;
    if ((size_t)written >= sizeof message) written = sizeof message - 1;
    message[written] = 0;
    emit(tag, message);
}

__attribute__((visibility("default")))
int __android_log_write(int priority, const char *tag, const char *text) {
    (void)priority;
    emit(tag, text);
    return 1;
}

__attribute__((visibility("default")))
int __android_log_buf_write(int buffer, int priority, const char *tag, const char *text) {
    (void)buffer;
    return __android_log_write(priority, tag, text);
}

__attribute__((visibility("default")))
int __android_log_print(int priority, const char *tag, const char *format, ...) {
    va_list args;
    __builtin_va_start(args, format);
    emit_format(tag, format, args);
    __builtin_va_end(args);
    (void)priority;
    return 1;
}

__attribute__((visibility("default")))
int __android_log_vprint(int priority, const char *tag, const char *format, va_list args) {
    (void)priority;
    emit_format(tag, format, args);
    return 1;
}

__attribute__((visibility("default")))
void __android_log_assert(const char *condition, const char *tag, const char *format, ...) {
    if (condition != 0) {
        emit(tag, condition);
    }
    if (format != 0) {
        va_list args;
        __builtin_va_start(args, format);
        emit_format(tag, format, args);
        __builtin_va_end(args);
    }
    write(2, "log: fatal\n", 11);
}

/*
 * New liblog logger ABI (Android 11+). libbase's LogMessage goes through
 * __android_log_write_log_message instead of __android_log_print, so the
 * old shims above never see a FATAL from libart/libbase. Defining the new
 * entry points keeps those messages on the console.
 */
struct silver_log_message {
    int struct_size;
    int buffer_id;
    int priority;
    const char *tag;
    const char *file;
    unsigned int line;
    const char *message;
};

static void emit_message(const struct silver_log_message *message) {
    if (message == 0 || message->message == 0) return;
    write(2, "log: ", 5);
    if (message->tag != 0) {
        write(2, message->tag, text_len(message->tag));
        write(2, ": ", 2);
    }
    write(2, message->message, text_len(message->message));
    write(2, "\n", 1);
}

__attribute__((visibility("default")))
void __android_log_write_log_message(struct silver_log_message *message) {
    emit_message(message);
}

__attribute__((visibility("default")))
void __android_log_logd_logger(const struct silver_log_message *message) {
    emit_message(message);
}

__attribute__((visibility("default")))
void *__android_log_set_logger(void *logger) {
    (void)logger;
    return 0;
}
