/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/*
 * A game's view of a pad's motion: SDL2's game controller API, which pairs a
 * pad with the motion sensor node that shares its uniq when it opens the pad.
 * Each controller is opened as it appears, its accelerometer and gyroscope
 * enabled where it has them, and every arrival, removal, and sensor reading
 * printed as one JSON line for the driving test:
 *
 *   {"kind":"added","name":...,"accel":true,"gyro":true}
 *   {"kind":"sensor","sensor":"accel","data":[x,y,z]}   (m/s², rad/s for gyro)
 *   {"kind":"removed"}
 *
 *   sdl_sensor_probe [seconds]
 *
 * libSDL2 is loaded at run time (SDL2_LIB when set), so building this needs no
 * SDL headers; without a libSDL2 to load, one "unavailable" line is printed
 * and the exit status says so, for a suite to skip on rather than fail. Built
 * and run by tests/e2e/gamepad_motion.spec.ts.
 */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#define UNAVAILABLE_EXIT 3
#define SDL_INIT_JOYSTICK 0x200u
#define SDL_INIT_GAMECONTROLLER 0x2000u
#define SDL_INIT_SENSOR 0x8000u
#define SDL_CONTROLLERDEVICEADDED 0x653u
#define SDL_CONTROLLERDEVICEREMOVED 0x654u
#define SDL_CONTROLLERSENSORUPDATE 0x659u
#define SDL_SENSOR_ACCEL 1
#define SDL_SENSOR_GYRO 2

/* The members of SDL_Event this reads: the type, the device index or instance,
 * and a sensor event's sensor and readings. */
typedef union {
    uint32_t type;
    struct { uint32_t type, timestamp; int32_t which; } cdevice;
    struct { uint32_t type, timestamp; int32_t which, sensor; float data[3]; } csensor;
    uint8_t padding[64];
} sdl_event;

static struct {
    int (*Init)(uint32_t);
    const char *(*GetError)(void);
    int (*PollEvent)(sdl_event *);
    void *(*GameControllerOpen)(int);
    const char *(*GameControllerName)(void *);
    int (*GameControllerHasSensor)(void *, int);
    int (*GameControllerSetSensorEnabled)(void *, int, int);
    void (*Delay)(uint32_t);
    void (*Quit)(void);
} sdl;

static int load(void) {
    const char *names[] = { getenv("SDL2_LIB"), "libSDL2-2.0.so.0", "libSDL2.so" };
    void *lib = NULL;
    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]) && !lib; i++) {
        if (names[i] && *names[i]) lib = dlopen(names[i], RTLD_NOW);
    }
    if (!lib) return 0;
#define SYM(field, name) if (!(*(void **)&sdl.field = dlsym(lib, name))) return 0
    SYM(Init, "SDL_Init");
    SYM(GetError, "SDL_GetError");
    SYM(PollEvent, "SDL_PollEvent");
    SYM(GameControllerOpen, "SDL_GameControllerOpen");
    SYM(GameControllerName, "SDL_GameControllerName");
    SYM(GameControllerHasSensor, "SDL_GameControllerHasSensor");
    SYM(GameControllerSetSensorEnabled, "SDL_GameControllerSetSensorEnabled");
    SYM(Delay, "SDL_Delay");
    SYM(Quit, "SDL_Quit");
#undef SYM
    return 1;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IOLBF, 0);
    double seconds = argc > 1 ? atof(argv[1]) : 20.0;
    if (!load()) {
        printf("{\"kind\":\"unavailable\",\"error\":\"no libSDL2 to load\"}\n");
        return UNAVAILABLE_EXIT;
    }
    if (sdl.Init(SDL_INIT_JOYSTICK | SDL_INIT_GAMECONTROLLER | SDL_INIT_SENSOR) < 0) {
        printf("{\"kind\":\"error\",\"error\":\"%s\"}\n", sdl.GetError());
        return 1;
    }
    printf("{\"kind\":\"ready\"}\n");
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    for (;;) {
        sdl_event ev;
        while (sdl.PollEvent(&ev)) {
            if (ev.type == SDL_CONTROLLERDEVICEADDED) {
                void *pad = sdl.GameControllerOpen(ev.cdevice.which);
                if (!pad) continue;
                int accel = sdl.GameControllerHasSensor(pad, SDL_SENSOR_ACCEL);
                int gyro = sdl.GameControllerHasSensor(pad, SDL_SENSOR_GYRO);
                if (accel) sdl.GameControllerSetSensorEnabled(pad, SDL_SENSOR_ACCEL, 1);
                if (gyro) sdl.GameControllerSetSensorEnabled(pad, SDL_SENSOR_GYRO, 1);
                const char *name = sdl.GameControllerName(pad);
                printf("{\"kind\":\"added\",\"name\":\"%s\",\"accel\":%s,\"gyro\":%s}\n", name ? name : "",
                       accel ? "true" : "false", gyro ? "true" : "false");
            } else if (ev.type == SDL_CONTROLLERDEVICEREMOVED) {
                printf("{\"kind\":\"removed\"}\n");
            } else if (ev.type == SDL_CONTROLLERSENSORUPDATE) {
                printf("{\"kind\":\"sensor\",\"sensor\":\"%s\",\"data\":[%.4f,%.4f,%.4f]}\n",
                       ev.csensor.sensor == SDL_SENSOR_GYRO ? "gyro" : "accel",
                       ev.csensor.data[0], ev.csensor.data[1], ev.csensor.data[2]);
            }
        }
        clock_gettime(CLOCK_MONOTONIC, &now);
        if ((double)(now.tv_sec - start.tv_sec) + (now.tv_nsec - start.tv_nsec) / 1e9 > seconds) break;
        sdl.Delay(5);
    }
    sdl.Quit();
    return 0;
}
