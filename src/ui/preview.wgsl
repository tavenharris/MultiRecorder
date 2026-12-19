// The egui callback supplies the letterboxed viewport. NV12 rows start at the top.
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}

@vertex fn triangle(@builtin(vertex_index) index: u32) -> Vertex {
    let uv = vec2f(f32((index << 1u) & 2u), f32(index & 2u));
    return Vertex(vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0), uv);
}

@group(0) @binding(0) var luma: texture_2d<f32>;
@group(0) @binding(1) var chroma: texture_2d<f32>;
@group(0) @binding(2) var linear_sampler: sampler;

fn rgb(uv: vec2f) -> vec3f {
    let y = (textureSample(luma, linear_sampler, uv).r * 255.0 - 16.0) / 219.0;
    let cbcr = (textureSample(chroma, linear_sampler, uv).rg * 255.0 - 128.0) / 224.0;
    // BT.601 limited range, with interleaved Cb then Cr.
    return saturate(vec3f(y + 1.402 * cbcr.y,
                          y - 0.344136 * cbcr.x - 0.714136 * cbcr.y,
                          y + 1.772 * cbcr.x));
}

@fragment fn gamma(v: Vertex) -> @location(0) vec4f {
    return vec4f(rgb(v.uv), 1.0);
}

// An sRGB attachment applies its own transfer function on write.
@fragment fn linear(v: Vertex) -> @location(0) vec4f {
    let c = rgb(v.uv);
    return vec4f(select(pow((c + 0.055) / 1.055, vec3f(2.4)), c / 12.92, c <= vec3f(0.04045)), 1.0);
}
