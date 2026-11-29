#include <cuda_runtime.h>

#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>

constexpr int kSampleCount = 1 << 20;
constexpr int kThreadsPerBlock = 256;
constexpr int kMeasuredLaunches = 200;

__host__ __device__ std::uint32_t mix_sample(std::uint32_t sample) {
    sample ^= sample >> 16;
    sample *= 0x7feb352du;
    sample ^= sample >> 15;
    sample *= 0x846ca68bu;
    return sample ^ (sample >> 16);
}

__global__ void generate_samples(std::uint32_t* output, int count) {
    const int index = blockIdx.x * blockDim.x + threadIdx.x;
    if (index < count) {
        output[index] = mix_sample(static_cast<std::uint32_t>(index));
    }
}

bool check(cudaError_t status, const char* operation) {
    if (status == cudaSuccess) {
        return true;
    }
    std::fprintf(stderr, "%s: %s\n", operation, cudaGetErrorString(status));
    return false;
}

bool measure_generation(std::uint32_t* output, int blocks) {
    cudaEvent_t start = nullptr;
    cudaEvent_t stop = nullptr;
    float milliseconds = 0;
    bool measured = check(cudaEventCreate(&start), "Başlangıç olayı oluştur") &&
                    check(cudaEventCreate(&stop), "Bitiş olayı oluştur") &&
                    check(cudaEventRecord(start), "Başlangıç olayını kaydet");
    if (measured) {
        for (int launch = 0; launch < kMeasuredLaunches; ++launch) {
            generate_samples<<<blocks, kThreadsPerBlock>>>(output, kSampleCount);
        }
        measured = check(cudaGetLastError(), "Ölçülen çekirdekleri başlat") &&
                   check(cudaEventRecord(stop), "Bitiş olayını kaydet") &&
                   check(cudaEventSynchronize(stop), "Ölçülen çekirdekleri bekle") &&
                   check(cudaEventElapsedTime(&milliseconds, start, stop),
                         "GPU geçen süresini ölç");
    }
    if (stop != nullptr) {
        measured = check(cudaEventDestroy(stop), "Bitiş olayını yok et") && measured;
    }
    if (start != nullptr) {
        measured = check(cudaEventDestroy(start), "Başlangıç olayını yok et") && measured;
    }
    if (!measured || milliseconds <= 0) {
        return false;
    }
    const double samples = static_cast<double>(kSampleCount) * kMeasuredLaunches;
    std::printf("%.2f milyon örnek/sn (%d GPU çalıştırmasında %.3f ms)\n",
                samples / milliseconds / 1000.0, kMeasuredLaunches, milliseconds);
    return true;
}

bool measure_end_to_end(std::uint32_t* device_samples,
                        std::vector<std::uint32_t>& samples, int blocks) {
    const auto bytes = samples.size() * sizeof(samples.front());
    const auto start = std::chrono::steady_clock::now();
    for (int launch = 0; launch < kMeasuredLaunches; ++launch) {
        generate_samples<<<blocks, kThreadsPerBlock>>>(device_samples, kSampleCount);
        if (!check(cudaGetLastError(), "Sentetik çekirdeği başlat") ||
            !check(cudaMemcpy(samples.data(), device_samples, bytes,
                              cudaMemcpyDeviceToHost), "GPU sonuçlarını oku")) {
            return false;
        }
        for (int index = 0; index < kSampleCount; ++index) {
            if (samples[index] != mix_sample(static_cast<std::uint32_t>(index))) {
                std::fprintf(stderr, "CPU/GPU uyuşmazlığı: çalıştırma %d, örnek %d\n",
                             launch + 1, index);
                return false;
            }
        }
    }
    const std::chrono::duration<double> elapsed = std::chrono::steady_clock::now() - start;
    const auto total_samples = static_cast<std::uint64_t>(kSampleCount) * kMeasuredLaunches;
    std::printf("%.2f milyon örnek/sn uçtan uca (%.3f ms, %llu örnek doğrulandı)\n",
                total_samples / elapsed.count() / 1e6, elapsed.count() * 1e3,
                static_cast<unsigned long long>(total_samples));
    return true;
}

int main() {
    cudaDeviceProp device{};
    if (!check(cudaGetDeviceProperties(&device, 0), "CUDA cihazı 0 okunuyor")) {
        return 1;
    }

    std::vector<std::uint32_t> samples(kSampleCount);
    const auto bytes = samples.size() * sizeof(samples.front());
    std::uint32_t* device_samples = nullptr;
    if (!check(cudaMalloc(&device_samples, bytes), "GPU tamponu ayır")) {
        return 1;
    }

    const int blocks = (kSampleCount + kThreadsPerBlock - 1) / kThreadsPerBlock;
    generate_samples<<<blocks, kThreadsPerBlock>>>(device_samples, kSampleCount);
    const bool copied = check(cudaGetLastError(), "Sentetik çekirdeği başlat") &&
                        check(cudaMemcpy(samples.data(), device_samples, bytes,
                                         cudaMemcpyDeviceToHost), "GPU sonuçlarını oku");
    const bool measured = copied && measure_generation(device_samples, blocks) &&
                          measure_end_to_end(device_samples, samples, blocks);
    const bool freed = check(cudaFree(device_samples), "GPU tamponunu serbest bırak");
    if (!measured || !freed) {
        return 1;
    }

    std::printf("%s: sentetik CUDA testi geçti\n", device.name);
    return 0;
}
