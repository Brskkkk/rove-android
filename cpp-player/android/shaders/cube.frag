#version 450
layout(location = 0) in vec3 fragNormal;
layout(location = 1) in vec4 fragColor;
layout(location = 0) out vec4 outColor;
void main() {
    vec3 n = normalize(fragNormal);
    float diffuse = max(dot(n, normalize(vec3(0.4, 0.8, 0.3))), 0.0);
    float shade = 0.55 + 0.45 * diffuse;
    outColor = vec4(fragColor.rgb * shade, fragColor.a);
}
