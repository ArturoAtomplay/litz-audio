#include "oboe_adapter.h"
#include <algorithm>
#include <array>
#include <atomic>
#include <memory>
#include <oboe/FullDuplexStream.h>
#include <oboe/Oboe.h>
#include <oboe/OboeExtensions.h>
#include <pthread.h>
#include <sys/resource.h>
#include <system_error>
#include <thread>
#include <unistd.h>

struct Faults {
    std::atomic<int> error{0};
};
struct Events : oboe::AudioStreamErrorCallback, oboe::AudioStreamRoutingCallback {
    void *bridge;
    std::shared_ptr<Faults> faults;
    std::atomic<int> inputId{0}, outputId{0};
    std::atomic<bool> armed{false};
    Events(void *b, std::shared_ptr<Faults> f) : bridge(b), faults(std::move(f)) {}
    void fault(int direction) {
        faults->error.fetch_or(direction);
        litz_fault(bridge);
    }
    bool onError(oboe::AudioStream *stream, oboe::Result) override {
        fault(stream->getDirection() == oboe::Direction::Input ? 1 : 2);
        return true; // owner stops output before closing a nonblocking input
    }
    void onRoutingChanged(oboe::AudioStream *stream, const int32_t *ids, int32_t count) override {
        bool in = stream->getDirection() == oboe::Direction::Input;
        int expected = in ? inputId.load() : outputId.load();
        if (armed.load() && (count != 1 || (expected != 0 && ids[0] != expected)))
            fault(in ? 1 : 2);
    }
};
struct LitzAudio : oboe::FullDuplexStream {
    void *bridge;
    std::shared_ptr<oboe::AudioStream> input, output;
    std::shared_ptr<Faults> faults = std::make_shared<Faults>();
    std::shared_ptr<Events> events = std::make_shared<Events>(bridge, faults);
    std::array<float, 2048> scratch{};
    int32_t outputXruns = 0;
    bool pulling = false;
    std::thread reader;
    std::atomic<bool> reading{false};

    explicit LitzAudio(void *b) : bridge(b) {}
    // Like oboe::LatencyTuner: start at two bursts, add one per xrun.
    void tuneOutput(oboe::AudioStream *stream) {
        auto xruns = stream->getXRunCount();
        if (!xruns || xruns.value() <= outputXruns)
            return;
        outputXruns = xruns.value();
        int32_t next = stream->getBufferSizeInFrames() + stream->getFramesPerBurst();
        if (next <= stream->getBufferCapacityInFrames())
            stream->setBufferSizeInFrames(next);
    }
    oboe::DataCallbackResult onAudioReady(oboe::AudioStream *stream, void *data,
                                          int32_t frames) override {
        if (faults->error.load() != 0) {
            if (stream == output.get())
                std::fill_n(static_cast<float *>(data), frames * 2, 0.f);
            return oboe::DataCallbackResult::Stop;
        }
        if (stream == output.get())
            tuneOutput(stream);
        if (stream == input.get()) {
            litz_capture(bridge, static_cast<float *>(data), frames);
        } else if (input) {
            auto result = oboe::FullDuplexStream::onAudioReady(stream, data, frames);
            if (result == oboe::DataCallbackResult::Stop)
                events->fault(1);
            return result;
        } else {
            litz_render(bridge, static_cast<float *>(data), frames);
        }
        return oboe::DataCallbackResult::Continue;
    }
    void pull() {
        pthread_setname_np(pthread_self(), "litz-capture");
        setpriority(PRIO_PROCESS, gettid(), -16);
        std::array<float, 480> block{};
        while (reading.load() && faults->error.load() == 0) {
            auto result = input->read(block.data(), block.size(), 1000000000);
            if (!result || result.value() == 0) {
                if (reading.load())
                    events->fault(1);
                return;
            }
            litz_capture(bridge, block.data(), result.value());
        }
    }
    oboe::DataCallbackResult onBothStreamsReady(const void *capture, int captured, void *render,
                                                int frames) override {
        if (captured > 0)
            litz_capture(bridge, static_cast<const float *>(capture), captured);
        // Hardware clocks can differ. After upstream's normal read, consume a
        // bounded remainder so a faster input does not accumulate stale samples.
        auto available = input->getAvailableFrames();
        if (!available) {
            events->fault(1);
            return oboe::DataCallbackResult::Stop;
        }
        if (available.value() > 0) {
            auto result =
                input->read(scratch.data(),
                            std::min(available.value(), static_cast<int32_t>(scratch.size())), 0);
            if (!result) {
                events->fault(1);
                return oboe::DataCallbackResult::Stop;
            }
            if (result.value() > 0)
                litz_capture(bridge, scratch.data(), result.value());
        }
        litz_render(bridge, static_cast<float *>(render), frames);
        return oboe::DataCallbackResult::Continue;
    }
    oboe::Result open(bool mic, bool playback, int inId, int outId, int source) {
        events->inputId = inId;
        events->outputId = outId;
        auto make = [&](bool isInput, int id, std::shared_ptr<oboe::AudioStream> &s) {
            oboe::AudioStreamBuilder b;
            // No API is forced: Oboe uses OpenSL ES where AAudio is missing or broken.
            b.setDirection(isInput ? oboe::Direction::Input : oboe::Direction::Output)
                ->setPerformanceMode(oboe::PerformanceMode::LowLatency)
                ->setSharingMode(oboe::SharingMode::Exclusive)
                ->setFormat(oboe::AudioFormat::Float)
                ->setChannelCount(isInput ? 1 : 2)
                ->setDeviceId(id)
                ->setInputPreset(static_cast<oboe::InputPreset>(source))
                ->setUsage(oboe::Usage::Media)
                ->setContentType(oboe::ContentType::Music)
                ->setErrorCallback(events)
                ->setRoutingCallback(events);
            // After a partial buffer, a legacy AudioRecord callback thread sleeps
            // for 1.1x the missing frames instead of waiting for the server, so a
            // burst written in pieces reaches the callback a period late. A
            // blocking read waits for the server.
            bool micOnly = isInput && !playback;
            bool pull = micOnly && oboe::AudioStreamBuilder::isAAudioRecommended() &&
                        !oboe::OboeExtensions::isMMapSupported();
            // Open at native hardware rate first. On a non-48k route use Oboe's
            // explicit native-rate software converter, not Android's slow mixer
            // rate conversion. The wire/engine clock remains 48k.
            if (!isInput || !playback)
                b.setDataCallback(pull ? nullptr : this);
            if (isInput && output)
                b.setBufferCapacityInFrames(output->getBufferCapacityInFrames() * 2);
            auto tryOpen = [&]() {
                s.reset();
                auto result = b.openStream(s);
                if (result != oboe::Result::OK) {
                    s.reset();
                    b.setSharingMode(oboe::SharingMode::Shared);
                    result = b.openStream(s);
                }
                return result;
            };
            auto result = tryOpen();
            if (result != oboe::Result::OK)
                return result;
            if (s->getSampleRate() != 48000) {
                s->close();
                s.reset();
                b.setSampleRate(48000)->setSampleRateConversionQuality(
                    oboe::SampleRateConversionQuality::Medium);
                result = tryOpen();
                if (result != oboe::Result::OK)
                    return result;
            }
            if (micOnly) {
                bool legacy =
                    s->usesAAudio() && (pull || !oboe::OboeExtensions::isMMapUsed(s.get()));
                if (legacy != pull) {
                    pull = legacy;
                    s->close();
                    b.setDataCallback(pull ? nullptr : this);
                    result = tryOpen();
                    if (result != oboe::Result::OK)
                        return result;
                }
                if (pull && !s->usesAAudio())
                    return oboe::Result::ErrorInternal;
                pulling = pull;
            }
            if (s->getSampleRate() != 48000 || s->getFormat() != oboe::AudioFormat::Float ||
                s->getChannelCount() != (isInput ? 1 : 2) || (id != 0 && s->getDeviceId() != id))
                return oboe::Result::ErrorInvalidFormat;
            if (!isInput)
                s->setBufferSizeInFrames(s->getFramesPerBurst() * 2);
            return oboe::Result::OK;
        };
        if (playback) {
            auto r = make(false, outId, output);
            if (r != oboe::Result::OK)
                return r;
        }
        if (mic) {
            auto result = make(true, inId, input);
            if (result != oboe::Result::OK)
                return result;
        }
        if (input && output) {
            setSharedInputStream(input);
            setSharedOutputStream(output);
        }
        return oboe::Result::OK;
    }
    ~LitzAudio() {
        if (reader.joinable()) {
            // stop() interrupts a blocking read; close only once the reader is gone.
            reading.store(false);
            input->stop();
            reader.join();
        }
        // stop() waits for the callback, unlike requestStop(). Never close the
        // nonblocking input until no output callback can reference it.
        if (output) {
            output->stop();
            output->close();
        }
        if (input) {
            input->stop();
            input->close();
        }
    }
};
extern "C" LitzAudio *litz_audio_open(void *b, bool mic, bool playback, int in, int out,
                                      int source) {
    auto audio = std::make_unique<LitzAudio>(b);
    if (audio->open(mic, playback, in, out, source) != oboe::Result::OK)
        return nullptr;
    return audio.release();
}
extern "C" int litz_audio_start(LitzAudio *a) {
    a->events->armed.store(true);
    if ((a->input && a->events->inputId.load() != 0 &&
         a->input->getDeviceId() != a->events->inputId.load()) ||
        (a->output && a->events->outputId.load() != 0 &&
         a->output->getDeviceId() != a->events->outputId.load()) ||
        a->faults->error.load() != 0)
        return -1;
    if (a->input && a->output)
        return static_cast<int>(a->start());
    auto r = a->input ? a->input->requestStart() : oboe::Result::OK;
    if (r == oboe::Result::OK && a->pulling) {
        a->reading.store(true);
        try {
            a->reader = std::thread(&LitzAudio::pull, a);
        } catch (const std::system_error &) {
            a->reading.store(false);
            return static_cast<int>(oboe::Result::ErrorInternal);
        }
    }
    if (r == oboe::Result::OK && a->output)
        r = a->output->requestStart();
    return static_cast<int>(r);
}
extern "C" void litz_audio_close(LitzAudio *a) { delete a; }
extern "C" void litz_audio_info(LitzAudio *a, LitzAudioInfo *i) {
    *i = {};
    i->error = a->faults->error.load();
    i->source = a->input ? static_cast<int32_t>(a->input->getInputPreset()) : 0;
    auto fill = [](const std::shared_ptr<oboe::AudioStream> &s, int32_t &rate, int32_t &exclusive,
                   int32_t &low, int32_t &buffer, int32_t &xruns) {
        if (!s)
            return;
        rate = s->getSampleRate();
        exclusive = s->getSharingMode() == oboe::SharingMode::Exclusive;
        low = s->getPerformanceMode() == oboe::PerformanceMode::LowLatency;
        buffer = s->getBufferSizeInFrames();
        auto x = s->getXRunCount();
        xruns = x ? x.value() : -1;
    };
    fill(a->input, i->input_rate, i->input_exclusive, i->input_low_latency, i->input_buffer,
         i->input_xruns);
    fill(a->output, i->output_rate, i->output_exclusive, i->output_low_latency, i->output_buffer,
         i->output_xruns);
}
