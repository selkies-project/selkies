/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
 * The part of libpulse's API the server calls, loaded at run time: linked as a static
 * libpulse.a in place of the library itself, so the server needs nothing but the C library
 * to start.
 *
 * libpulse (LGPL) stays a file of its own that can be replaced: every function forwards to
 * the `libpulse.so.0` opened on the first call, which the server's run path finds in the
 * bundle's `lib/selkies` ahead of the host's. Where there is none, pa_mainloop_new returns
 * NULL, which every caller already takes for no audio, and nothing else that needs the
 * library can be reached without a main loop; the library's version answers with a string
 * all the same, as its caller reads it unchecked. A function the server starts to call has
 * to be added here, or the server does not link.
 */

#include <dlfcn.h>
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>

#include <pulse/pulseaudio.h>

static void *libpulse;
static pthread_once_t libpulse_once = PTHREAD_ONCE_INIT;

static void
open_libpulse(void)
{
    libpulse = dlopen("libpulse.so.0", RTLD_NOW | RTLD_LOCAL);
}

/* libpulse's `name`, or NULL where there is no libpulse or it lacks it. */
static void *
resolve(const char *name)
{
    pthread_once(&libpulse_once, open_libpulse);
    return libpulse ? dlsym(libpulse, name) : NULL;
}

/* A forwarder returning `fallback` where libpulse has no `name`. The pointer is cached in a
 * static that two threads may both fill on a first call, with the same value either way. */
#define FORWARD(ret, name, params, args, fallback)            \
    ret name params                                           \
    {                                                         \
        static ret (*fn) params;                              \
        if (!fn)                                              \
            fn = (ret (*) params) resolve(#name);             \
        if (!fn)                                              \
            return fallback;                                  \
        return fn args;                                       \
    }

#define FORWARD_VOID(name, params, args)                      \
    void name params                                          \
    {                                                         \
        static void (*fn) params;                             \
        if (!fn)                                              \
            fn = (void (*) params) resolve(#name);            \
        if (fn)                                               \
            fn args;                                          \
    }

FORWARD(size_t, pa_bytes_per_second, (const pa_sample_spec *spec), (spec), 0)
FORWARD(pa_channel_map *, pa_channel_map_parse,
        (pa_channel_map *map, const char *s), (map, s), NULL)
FORWARD(int, pa_context_connect,
        (pa_context *c, const char *server, pa_context_flags_t flags, const pa_spawn_api *api),
        (c, server, flags, api), -PA_ERR_NOTSUPPORTED)
FORWARD_VOID(pa_context_disconnect, (pa_context *c), (c))
FORWARD(int, pa_context_errno, (const pa_context *c), (c), -PA_ERR_NOTSUPPORTED)
FORWARD(pa_operation *, pa_context_get_server_info,
        (pa_context *c, pa_server_info_cb_t cb, void *userdata), (c, cb, userdata), NULL)
FORWARD(pa_operation *, pa_context_get_sink_info_list,
        (pa_context *c, pa_sink_info_cb_t cb, void *userdata), (c, cb, userdata), NULL)
FORWARD(pa_operation *, pa_context_get_sink_input_info_list,
        (pa_context *c, pa_sink_input_info_cb_t cb, void *userdata), (c, cb, userdata), NULL)
FORWARD(pa_operation *, pa_context_get_source_info_by_name,
        (pa_context *c, const char *name, pa_source_info_cb_t cb, void *userdata),
        (c, name, cb, userdata), NULL)
FORWARD(pa_operation *, pa_context_get_source_info_list,
        (pa_context *c, pa_source_info_cb_t cb, void *userdata), (c, cb, userdata), NULL)
FORWARD(pa_operation *, pa_context_get_source_output_info_list,
        (pa_context *c, pa_source_output_info_cb_t cb, void *userdata), (c, cb, userdata), NULL)
FORWARD(pa_context_state_t, pa_context_get_state, (const pa_context *c), (c), PA_CONTEXT_FAILED)
FORWARD(pa_operation *, pa_context_load_module,
        (pa_context *c, const char *name, const char *argument, pa_context_index_cb_t cb,
        void *userdata), (c, name, argument, cb, userdata), NULL)
FORWARD(pa_operation *, pa_context_move_source_output_by_index,
        (pa_context *c, uint32_t idx, uint32_t source_idx, pa_context_success_cb_t cb,
        void *userdata), (c, idx, source_idx, cb, userdata), NULL)
FORWARD(pa_context *, pa_context_new,
        (pa_mainloop_api *mainloop, const char *name), (mainloop, name), NULL)
FORWARD(pa_context *, pa_context_new_with_proplist,
        (pa_mainloop_api *mainloop, const char *name, const pa_proplist *proplist),
        (mainloop, name, proplist), NULL)
FORWARD(pa_context *, pa_context_ref, (pa_context *c), (c), NULL)
FORWARD(pa_operation *, pa_context_set_default_sink,
        (pa_context *c, const char *name, pa_context_success_cb_t cb, void *userdata),
        (c, name, cb, userdata), NULL)
FORWARD(pa_operation *, pa_context_set_default_source,
        (pa_context *c, const char *name, pa_context_success_cb_t cb, void *userdata),
        (c, name, cb, userdata), NULL)
FORWARD(pa_operation *, pa_context_unload_module,
        (pa_context *c, uint32_t idx, pa_context_success_cb_t cb, void *userdata),
        (c, idx, cb, userdata), NULL)
FORWARD_VOID(pa_context_unref, (pa_context *c), (c))
FORWARD_VOID(pa_format_info_free, (pa_format_info *f), (f))
FORWARD(size_t, pa_frame_size, (const pa_sample_spec *spec), (spec), 0)
FORWARD(const char *, pa_get_library_version, (void), (), "0.0.0")
FORWARD(int, pa_mainloop_dispatch, (pa_mainloop *m), (m), -PA_ERR_NOTSUPPORTED)
FORWARD_VOID(pa_mainloop_free, (pa_mainloop *m), (m))
FORWARD(pa_mainloop_api *, pa_mainloop_get_api, (pa_mainloop *m), (m), NULL)
FORWARD(pa_mainloop *, pa_mainloop_new, (void), (), NULL)
FORWARD(int, pa_mainloop_poll, (pa_mainloop *m), (m), -PA_ERR_NOTSUPPORTED)
FORWARD(int, pa_mainloop_prepare, (pa_mainloop *m, int timeout), (m, timeout), -PA_ERR_NOTSUPPORTED)
FORWARD_VOID(pa_operation_unref, (pa_operation *o), (o))
FORWARD_VOID(pa_proplist_free, (pa_proplist *p), (p))
FORWARD(const char *, pa_proplist_gets, (const pa_proplist *p, const char *key), (p, key), NULL)
FORWARD(const char *, pa_proplist_iterate, (const pa_proplist *p, void **state), (p, state), NULL)
FORWARD(pa_proplist *, pa_proplist_new, (void), (), NULL)
FORWARD(int, pa_proplist_sets,
        (pa_proplist *p, const char *key, const char *value), (p, key, value),
        -PA_ERR_NOTSUPPORTED)
FORWARD(int, pa_stream_connect_playback,
        (pa_stream *s, const char *dev, const pa_buffer_attr *attr, pa_stream_flags_t flags,
        const pa_cvolume *volume, pa_stream *sync_stream),
        (s, dev, attr, flags, volume, sync_stream), -PA_ERR_NOTSUPPORTED)
FORWARD(int, pa_stream_connect_record,
        (pa_stream *s, const char *dev, const pa_buffer_attr *attr, pa_stream_flags_t flags),
        (s, dev, attr, flags), -PA_ERR_NOTSUPPORTED)
FORWARD(int, pa_stream_disconnect, (pa_stream *s), (s), -PA_ERR_NOTSUPPORTED)
FORWARD(int, pa_stream_drop, (pa_stream *p), (p), -PA_ERR_NOTSUPPORTED)
FORWARD(const pa_sample_spec *, pa_stream_get_sample_spec, (pa_stream *s), (s), NULL)
FORWARD(pa_stream_state_t, pa_stream_get_state, (const pa_stream *p), (p), PA_STREAM_FAILED)
FORWARD(pa_stream *, pa_stream_new,
        (pa_context *c, const char *name, const pa_sample_spec *ss, const pa_channel_map *map),
        (c, name, ss, map), NULL)
FORWARD(int, pa_stream_peek,
        (pa_stream *p, const void **data, size_t *nbytes), (p, data, nbytes),
        -PA_ERR_NOTSUPPORTED)
FORWARD_VOID(pa_stream_unref, (pa_stream *s), (s))
FORWARD(size_t, pa_stream_writable_size, (const pa_stream *p), (p), (size_t) -1)
FORWARD(int, pa_stream_write,
        (pa_stream *p, const void *data, size_t nbytes, pa_free_cb_t free_cb, int64_t offset,
        pa_seek_mode_t seek), (p, data, nbytes, free_cb, offset, seek), -PA_ERR_NOTSUPPORTED)
FORWARD(const char *, pa_strerror, (int error), (error), NULL)
FORWARD(size_t, pa_usec_to_bytes, (pa_usec_t t, const pa_sample_spec *spec), (t, spec), 0)
