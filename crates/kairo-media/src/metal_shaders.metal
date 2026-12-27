#include <metal_stdlib>
using namespace metal;

// Keep these layouts in sync with the #[repr(C)] parameter structs in
// metal.rs. All members are 32-bit so the alignment matches on both sides.

struct MotionParams {
    uint src_w;
    uint src_h;
    uint down_w;
    uint down_h;
    uint step;
    uint blocks_x;
    uint blocks_y;
    uint pad;
};

struct MidParams {
    uint src_w;
    uint src_h;
    uint step;
    uint blocks_x;
    uint blocks_y;
    uint mode; // 0 = blend, 1 = motion-compensated
    uint pad0;
    uint pad1;
};

struct ScaleParams {
    uint src_w;
    uint src_h;
    uint dst_w;
    uint dst_h;
    uint filter; // 0 = nearest, 1 = bilinear, 2 = bicubic, 3 = lanczos3
    uint pad0;
    uint pad1;
    uint pad2;
};

struct ConvertParams {
    uint src_w;
    uint src_h;
    uint dst_w;
    uint dst_h;
};

struct MotionVector {
    int2 offset;
    uint blend;
    uint pad;
};

// Downsample luma to at most 480 px wide for block-motion estimation.
kernel void luma_downsample(
    texture2d<float, access::read> src [[texture(0)]],
    texture2d<float, access::write> dst [[texture(1)]],
    constant MotionParams &p [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]])
{
    if (gid.x >= p.down_w || gid.y >= p.down_h) return;
    uint sx = min(gid.x * p.step, p.src_w - 1);
    uint sy = min(gid.y * p.step, p.src_h - 1);
    float4 c = src.read(uint2(sx, sy));
    // Match the CPU estimator's 77/150/29 >> 8 luma in 0..255 units.
    float y = (77.0f * c.r + 150.0f * c.g + 29.0f * c.b) * (255.0f / 256.0f);
    dst.write(float4(y, 0.0f, 0.0f, 1.0f), gid);
}

kernel void motion_estimate(
    texture2d<float, access::read> luma_prev [[texture(0)]],
    texture2d<float, access::read> luma_next [[texture(1)]],
    constant MotionParams &p [[buffer(0)]],
    device MotionVector *vectors [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]])
{
    if (gid.x >= p.blocks_x || gid.y >= p.blocks_y) return;
    const int block = 8;
    const int radius = 4;
    int x0 = int(gid.x) * block;
    int y0 = int(gid.y) * block;
    int bw = min(block, int(p.down_w) - x0);
    int bh = min(block, int(p.down_h) - y0);
    if (bw <= 0 || bh <= 0) {
        vectors[gid.y * p.blocks_x + gid.x] = MotionVector{int2(0, 0), 1u, 0u};
        return;
    }

    float zero_sad = 0.0f;
    for (int sy = 0; sy < bh; sy++) {
        for (int sx = 0; sx < bw; sx++) {
            float a = luma_prev.read(uint2(x0 + sx, y0 + sy)).r;
            float b = luma_next.read(uint2(x0 + sx, y0 + sy)).r;
            zero_sad += fabs(a - b);
        }
    }
    float best_sad = zero_sad;
    int best_dx = 0;
    int best_dy = 0;

    for (int dy = -radius; dy <= radius; dy++) {
        for (int dx = -radius; dx <= radius; dx++) {
            if (dx == 0 && dy == 0) continue;
            float sad = 0.0f;
            bool valid = true;
            for (int sy = 0; sy < bh && valid; sy++) {
                int ny = y0 + sy + dy;
                if (ny < 0 || ny >= int(p.down_h)) {
                    valid = false;
                    break;
                }
                for (int sx = 0; sx < bw; sx++) {
                    int nx = x0 + sx + dx;
                    if (nx < 0 || nx >= int(p.down_w)) {
                        valid = false;
                        break;
                    }
                    float a = luma_prev.read(uint2(x0 + sx, y0 + sy)).r;
                    float b = luma_next.read(uint2(nx, ny)).r;
                    sad += fabs(a - b);
                    if (sad >= best_sad) {
                        valid = false;
                        break;
                    }
                }
            }
            if (valid && sad < best_sad) {
                best_sad = sad;
                best_dx = dx;
                best_dy = dy;
            }
        }
    }

    float area = float(bw * bh);
    float threshold = min(64.0f * 24.0f, area * 24.0f);
    bool blend_only = best_sad > threshold;
    int hx = (best_dx * int(p.step)) / 2;
    int hy = (best_dy * int(p.step)) / 2;
    MotionVector v;
    v.offset = int2(hx, hy);
    v.blend = blend_only ? 1u : 0u;
    v.pad = 0u;
    vectors[gid.y * p.blocks_x + gid.x] = v;
}

kernel void midpoint(
    texture2d<float, access::read> prev [[texture(0)]],
    texture2d<float, access::read> next [[texture(1)]],
    texture2d<float, access::write> out [[texture(2)]],
    constant MidParams &p [[buffer(0)]],
    device const MotionVector *vectors [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]])
{
    if (gid.x >= p.src_w || gid.y >= p.src_h) return;
    float4 a;
    float4 b;
    if (p.mode == 0u) {
        a = prev.read(gid);
        b = next.read(gid);
    } else {
        int bx = clamp((int(gid.x) / int(p.step)) / 8, 0, int(p.blocks_x) - 1);
        int by = clamp((int(gid.y) / int(p.step)) / 8, 0, int(p.blocks_y) - 1);
        MotionVector v = vectors[by * p.blocks_x + bx];
        if (v.blend != 0u || (v.offset.x == 0 && v.offset.y == 0)) {
            a = prev.read(gid);
            b = next.read(gid);
        } else {
            int px = clamp(int(gid.x) - v.offset.x, 0, int(p.src_w) - 1);
            int py = clamp(int(gid.y) - v.offset.y, 0, int(p.src_h) - 1);
            int nx = clamp(int(gid.x) + v.offset.x, 0, int(p.src_w) - 1);
            int ny = clamp(int(gid.y) + v.offset.y, 0, int(p.src_h) - 1);
            a = prev.read(uint2(px, py));
            b = next.read(uint2(nx, ny));
        }
    }
    out.write(float4((a.rgb + b.rgb) * 0.5f, 1.0f), gid);
}

static inline float filter_weight(int filter, float x)
{
    float ax = fabs(x);
    if (filter == 1) {
        return ax < 1.0f ? 1.0f - ax : 0.0f;
    }
    if (filter == 2) {
        // Catmull-Rom bicubic.
        if (ax < 1.0f) return (1.5f * ax - 2.5f) * ax * ax + 1.0f;
        if (ax < 2.0f) return ((-0.5f * ax + 2.5f) * ax - 4.0f) * ax + 2.0f;
        return 0.0f;
    }
    if (filter == 3) {
        // Lanczos3.
        if (ax < 1e-6f) return 1.0f;
        if (ax >= 3.0f) return 0.0f;
        const float pi = 3.14159265358979323846f;
        float pix = pi * ax;
        return (sin(pix) / pix) * (sin(pix / 3.0f) / (pix / 3.0f));
    }
    return 0.0f;
}

static inline int filter_radius(int filter)
{
    if (filter == 1) return 1;
    if (filter == 2) return 2;
    if (filter == 3) return 3;
    return 0;
}

kernel void scale_horizontal(
    texture2d<float, access::read> src [[texture(0)]],
    texture2d<float, access::write> dst [[texture(1)]],
    constant ScaleParams &p [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]])
{
    if (gid.x >= p.dst_w || gid.y >= p.src_h) return;
    float coord = (float(gid.x) + 0.5f) * float(p.src_w) / float(p.dst_w) - 0.5f;
    float4 color = float4(0.0f);
    if (p.filter == 0u) {
        int ix = clamp(int(floor(coord + 0.5f)), 0, int(p.src_w) - 1);
        color = src.read(uint2(ix, gid.y));
    } else {
        int center = int(floor(coord));
        int radius = filter_radius(int(p.filter));
        float sum = 0.0f;
        for (int i = center - radius + 1; i <= center + radius; i++) {
            float w = filter_weight(int(p.filter), float(i) - coord);
            if (w == 0.0f) continue;
            int ix = clamp(i, 0, int(p.src_w) - 1);
            color += src.read(uint2(ix, gid.y)) * w;
            sum += w;
        }
        if (sum != 0.0f) color /= sum;
    }
    dst.write(float4(color.rgb, 1.0f), gid);
}

kernel void scale_vertical(
    texture2d<float, access::read> src [[texture(0)]],
    texture2d<float, access::write> dst [[texture(1)]],
    constant ScaleParams &p [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]])
{
    if (gid.x >= p.dst_w || gid.y >= p.dst_h) return;
    float coord = (float(gid.y) + 0.5f) * float(p.src_h) / float(p.dst_h) - 0.5f;
    float4 color = float4(0.0f);
    if (p.filter == 0u) {
        int iy = clamp(int(floor(coord + 0.5f)), 0, int(p.src_h) - 1);
        color = src.read(uint2(gid.x, iy));
    } else {
        int center = int(floor(coord));
        int radius = filter_radius(int(p.filter));
        float sum = 0.0f;
        for (int i = center - radius + 1; i <= center + radius; i++) {
            float w = filter_weight(int(p.filter), float(i) - coord);
            if (w == 0.0f) continue;
            int iy = clamp(i, 0, int(p.src_h) - 1);
            color += src.read(uint2(gid.x, iy)) * w;
            sum += w;
        }
        if (sum != 0.0f) color /= sum;
    }
    dst.write(float4(color.rgb, 1.0f), gid);
}

kernel void convert_nv12(
    texture2d<float, access::read> src [[texture(0)]],
    texture2d<float, access::write> y_plane [[texture(1)]],
    texture2d<float, access::write> cbcr_plane [[texture(2)]],
    constant ConvertParams &p [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]])
{
    uint cx = gid.x;
    uint cy = gid.y;
    uint chroma_w = p.dst_w / 2u;
    uint chroma_h = p.dst_h / 2u;
    if (cx >= chroma_w || cy >= chroma_h) return;

    uint x = cx * 2u;
    uint y = cy * 2u;
    auto read_rgb = [&](uint sx, uint sy) -> float3 {
        uint px = min(sx, p.src_w - 1u);
        uint py = min(sy, p.src_h - 1u);
        return src.read(uint2(px, py)).rgb;
    };
    float3 p00 = read_rgb(x, y);
    float3 p10 = read_rgb(x + 1u, y);
    float3 p01 = read_rgb(x, y + 1u);
    float3 p11 = read_rgb(x + 1u, y + 1u);

    auto luma = [](float3 c) -> float {
        return 0.299f * c.r + 0.587f * c.g + 0.114f * c.b;
    };
    y_plane.write(float4(luma(p00), 0.0f, 0.0f, 1.0f), uint2(x, y));
    y_plane.write(float4(luma(p10), 0.0f, 0.0f, 1.0f), uint2(x + 1u, y));
    y_plane.write(float4(luma(p01), 0.0f, 0.0f, 1.0f), uint2(x, y + 1u));
    y_plane.write(float4(luma(p11), 0.0f, 0.0f, 1.0f), uint2(x + 1u, y + 1u));

    // Full-range BT.601, matching GPUI's surface shader matrix.
    float3 avg = (p00 + p10 + p01 + p11) * 0.25f;
    float cb = -0.168736f * avg.r - 0.331264f * avg.g + 0.5f * avg.b + 0.5f;
    float cr = 0.5f * avg.r - 0.418688f * avg.g - 0.081312f * avg.b + 0.5f;
    cbcr_plane.write(float4(cb, cr, 0.0f, 1.0f), uint2(cx, cy));
}
