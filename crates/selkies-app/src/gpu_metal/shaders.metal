// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// What the Metal presenter draws with; the same as the shaders of the OpenGL one, `gpu_gl.rs`.

#include <metal_stdlib>
using namespace metal;

constexpr sampler smooth_sampler(filter::linear, mip_filter::linear, address::clamp_to_edge);

static float2 corner_of(uint id) {
    return float2(float(id & 1u), float((id >> 1u) & 1u));
}

static float4 place(float2 at, float2 size) {
    float2 ndc = (at / max(size, float2(1.0))) * 2.0 - 1.0;
    return float4(ndc.x, -ndc.y, 0.0, 1.0);
}

static float rounded_box(float2 p, float2 half_size, float radius) {
    float r = clamp(radius, 0.0f, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size + float2(r);
    return length(max(q, float2(0.0))) + min(max(q.x, q.y), 0.0f) - r;
}

static float chamfer_box(float2 p, float2 half_size, float chamfer) {
    float c = clamp(chamfer, 0.0f, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size;
    float box_d = max(q.x, q.y);
    float diag_d = (abs(p.x) + abs(p.y) - (half_size.x + half_size.y - c)) * 0.70710678f;
    return max(box_d, diag_d);
}

// --- the planes of a picture, to red, green, and blue ---

struct Levels {
    float4 black_scale;
    float4 range_paired;
    float4 mix;
};

struct PlaneOut {
    float4 position [[position]];
    float2 uv;
};

vertex PlaneOut plane_vertex(uint id [[vertex_id]]) {
    PlaneOut out;
    out.uv = float2(float((id << 1u) & 2u), float(id & 2u));
    out.position = float4(out.uv.x * 2.0 - 1.0, 1.0 - out.uv.y * 2.0, 0.0, 1.0);
    return out;
}

fragment float4 plane_fragment(PlaneOut in [[stage_in]],
                               constant Levels &levels [[buffer(0)]],
                               texture2d<float> first [[texture(0)]],
                               texture2d<float> second [[texture(1)]],
                               texture2d<float> third [[texture(2)]]) {
    float3 yuv;
    yuv.x = first.sample(smooth_sampler, in.uv).r;
    float2 pair = second.sample(smooth_sampler, in.uv).rg;
    yuv.y = pair.x;
    yuv.z = levels.range_paired.z > 0.5 ? pair.y : third.sample(smooth_sampler, in.uv).r;
    yuv = yuv * levels.black_scale.w - levels.black_scale.xyz;
    yuv.x *= levels.range_paired.x;
    yuv.y *= levels.range_paired.y;
    yuv.z *= levels.range_paired.y;
    float3 rgb = float3(yuv.x + levels.mix.x * yuv.z,
                        yuv.x + levels.mix.y * yuv.y + levels.mix.z * yuv.z,
                        yuv.x + levels.mix.w * yuv.y);
    return float4(clamp(rgb, float3(0.0), float3(1.0)), 1.0);
}

// --- a quad with a texture or a color, its corners rounded where asked for ---

struct Quad {
    float4 frame;
    float4 place;
    float4 uv;
    float4 border;
    float4 solid;
    // Whether it is opaque, the radius of its corners, its opacity, and the width of its rim.
    float4 style;
};

struct QuadOut {
    float4 position [[position]];
    float2 uv;
    float2 local;
};

vertex QuadOut quad_vertex(uint id [[vertex_id]], constant Quad &quad [[buffer(0)]]) {
    float2 corner = corner_of(id);
    QuadOut out;
    out.position = place(quad.place.xy + corner * quad.place.zw, quad.frame.xy);
    out.local = corner;
    out.uv = mix(quad.uv.xy, quad.uv.zw, corner);
    return out;
}

fragment float4 quad_fragment(QuadOut in [[stage_in]],
                              constant Quad &quad [[buffer(0)]],
                              texture2d<float> picture [[texture(0)]]) {
    float4 sampled = picture.sample(smooth_sampler, in.uv);
    float4 base = float4(sampled.rgb, mix(sampled.a, 1.0f, quad.style.x));
    if (quad.solid.a > 0.0) {
        base = quad.solid;
    }
    float3 rgb = base.rgb;
    float alpha = base.a * clamp(quad.style.z, 0.0f, 1.0f);
    float radius = quad.style.y;
    float rim_width = quad.style.w;
    float2 size = max(quad.place.zw, float2(1.0));
    float d = rounded_box((in.local - 0.5) * size, size * 0.5, radius);
    float aa = max(fwidth(d), 0.75f);
    float edge = 1.0;
    if (radius > 0.001 || rim_width > 0.001) {
        edge = clamp(0.5 - d / aa, 0.0, 1.0);
        if (edge <= 0.001) {
            discard_fragment();
        }
        if (rim_width > 0.001 && quad.border.a > 0.001) {
            float inner = clamp(0.5 - (d + rim_width) / aa, 0.0, 1.0);
            float rim = clamp(edge - inner, 0.0f, 1.0f) * quad.border.a;
            rgb = mix(rgb, quad.border.rgb, rim);
        }
    }
    return float4(rgb, alpha * edge);
}

// --- the interface, an instance of one quad for each of its shapes ---

struct Instance {
    float4 rect;
    float4 uv;
    float4 color0;
    float4 color1;
    float4 params;
};

struct ShapeOut {
    float4 position [[position]];
    float2 local;
    float2 at;
    float2 size;
    float2 uv;
    float4 raw_uv [[flat]];
    float4 color0 [[flat]];
    float4 color1 [[flat]];
    float4 params [[flat]];
};

vertex ShapeOut shape_vertex(uint id [[vertex_id]],
                             uint which [[instance_id]],
                             const device Instance *instances [[buffer(0)]],
                             constant float2 &viewport [[buffer(1)]]) {
    Instance shape = instances[which];
    float2 corner = corner_of(id);
    ShapeOut out;
    out.at = shape.rect.xy + corner * shape.rect.zw;
    out.position = place(out.at, viewport);
    out.local = corner;
    out.size = shape.rect.zw;
    out.uv = mix(shape.uv.xy, shape.uv.zw, corner);
    out.raw_uv = shape.uv;
    out.color0 = shape.color0;
    out.color1 = shape.color1;
    out.params = shape.params;
    return out;
}

static float4 gradient(float mode, float2 local, float4 c0, float4 c1) {
    if (mode > 3.5) {
        return mix(c0, c1, smoothstep(0.0f, 1.0f, local.x));
    }
    if (mode > 2.5) {
        return mix(c0, c1, smoothstep(0.0f, 1.0f, local.y));
    }
    if (mode > 1.5) {
        return mix(c0, c1, local.x);
    }
    if (mode > 0.5) {
        return mix(c0, c1, local.y);
    }
    return c0;
}

static float4 tinted(float3 rgb, float alpha) {
    if (alpha <= 0.001) {
        discard_fragment();
    }
    return float4(rgb * alpha, alpha);
}

fragment float4 shape_fragment(ShapeOut in [[stage_in]], texture2d<float> picture [[texture(0)]]) {
    float kind = in.params.w;
    // Edges are smoothed over a pixel of the screen, whichever its scale.
    float pixel = fwidth(in.at.x);
    float4 sampled = picture.sample(smooth_sampler, in.uv);
    float2 half_size = in.size * 0.5;
    float2 p = (in.local - 0.5) * in.size;
    float radius = in.params.x;

    // A glyph.
    if (kind > 4.5) {
        return tinted(in.color0.rgb, in.color0.a * sampled.r);
    }

    // An image, with a tint and edges that fade.
    if (kind > 3.5) {
        float cover = 1.0;
        if (radius > 0.5) {
            float d = rounded_box(p, half_size, radius);
            cover = clamp(0.5 - d / max(fwidth(d), 0.75f * pixel), 0.0, 1.0);
        }
        float4 fade = in.color1;
        if (fade.x > 0.001) {
            cover *= smoothstep(0.0f, fade.x, in.local.x);
        }
        if (fade.y > 0.001) {
            cover *= smoothstep(0.0f, fade.y, in.local.y);
        }
        if (fade.z > 0.001) {
            cover *= smoothstep(0.0f, fade.z, 1.0f - in.local.x);
        }
        if (fade.w > 0.001) {
            cover *= smoothstep(0.0f, fade.w, 1.0f - in.local.y);
        }
        float4 color = sampled * in.color0;
        return tinted(color.rgb, color.a * cover);
    }

    // A grid of dots.
    if (kind > 2.5) {
        float spacing = max(radius, 4.0f);
        float2 cell = fmod(in.local * in.size + spacing * 0.5, float2(spacing)) - spacing * 0.5;
        float dist = length(cell) - 0.85;
        float cover = clamp(0.5 - dist / max(fwidth(dist), 0.75f * pixel), 0.0, 1.0);
        return tinted(in.color0.rgb, in.color0.a * cover);
    }

    // A shadow or the glow of what has the focus.
    if (kind > 1.5) {
        float spread = max(in.params.y, 1.0f);
        float d = rounded_box(in.at - in.raw_uv.xy, in.raw_uv.zw, radius);
        float t = clamp(d / (spread * 1.35), 0.0, 1.0);
        float far = max(d, 0.0f) / spread;
        float fades = exp(-2.8 * far * far) * (1.0 - smoothstep(0.0f, 1.0f, t));
        return tinted(in.color0.rgb, in.color0.a * fades);
    }

    // A round glow.
    if (kind > 0.5) {
        float dist = length((in.local - 0.5) * 2.0);
        float t = clamp(1.0 - dist, 0.0, 1.0);
        float s = t * t * (3.0 - 2.0 * t);
        return tinted(in.color0.rgb, in.color0.a * s * s);
    }

    // A rectangle, filled or as an outline.
    float stroke = in.params.y;
    float chamfer = in.params.z;
    float d = chamfer > 0.5 ? chamfer_box(p, half_size, chamfer) : rounded_box(p, half_size, radius);
    float aa = max(fwidth(d), 0.75f * pixel);
    float4 color = gradient(in.raw_uv.x, in.local, in.color0, in.color1);
    float outline = max(d, -(d + stroke));
    float cover = clamp(0.5 - (stroke > 0.0 ? outline : d) / aa, 0.0, 1.0);
    return tinted(color.rgb, color.a * cover);
}
