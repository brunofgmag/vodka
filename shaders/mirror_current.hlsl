// The current light at this rasterised texel, not the reprojected history.
// Use the original vertex stage, root signature, scissor and render target.
Texture2D<float4> currentLight : register(t1, space2);

float4 main(float4 position : SV_Position) : SV_Target0 {
    return currentLight.Load(int3(int2(position.xy), 0));
}
