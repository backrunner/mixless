// Offline-only system classifier. No devices, network, or model downloads.
#import <Foundation/Foundation.h>
#import <AVFoundation/AVFoundation.h>
#import <SoundAnalysis/SoundAnalysis.h>
#include <math.h>
#include <stdint.h>
#include <string.h>

typedef struct {
    double start_sec, end_sec, confidence, acoustic_live, ambient_sustained;
} MixlessVoiceInterval;

@interface MixlessVoiceObserver : NSObject <SNResultsObserving>
@property MixlessVoiceInterval *output;
@property uint32_t capacity;
@property uint32_t count;
@property BOOL failed;
@end

static NSDictionary<NSString *, NSNumber *> *mixless_label_categories(void) {
    static NSDictionary<NSString *, NSNumber *> *map = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        map = @{
            // 1 = human voice
            @"singing": @1, @"speech": @1, @"rapping": @1, @"yodeling": @1,
            @"female_singing": @1, @"male_singing": @1, @"child_singing": @1,
            @"synthetic_singing": @1,
            // 2 = choir / humming / chant
            @"choir_singing": @2, @"humming": @2, @"chant": @2,
            // 3 = acoustic / organic band
            @"acoustic_guitar": @3, @"guitar": @3, @"electric_guitar": @3,
            @"plucked_string_instrument": @3, @"strum": @3, @"banjo": @3,
            @"mandolin": @3, @"ukulele": @3, @"steel_guitar_slide_guitar": @3,
            @"bass_guitar": @3, @"drum_kit": @3, @"snare_drum": @3,
            @"rimshot": @3, @"cymbal": @3, @"crash_cymbal": @3,
            @"ride_cymbal": @3, @"tambourine": @3, @"violin_fiddle": @3,
            @"piano": @3, @"rock_music": @3, @"country": @3,
            @"folk_music": @3, @"funk": @3, @"jazz": @3,
            // 4 = ambient / sustained
            @"ambient_music": @4, @"new_age_music": @4, @"drone": @4,
            @"bowed_string_instrument": @4, @"cello": @4, @"orchestra": @4,
            @"classical_music": @4, @"organ": @4, @"wind_instrument": @4,
            @"flute": @4, @"singing_bowl": @4, @"soundtrack_music": @4,
        };
    });
    return map;
}

@implementation MixlessVoiceObserver
- (void)request:(id<SNRequest>)request didProduceResult:(id<SNResult>)result {
    @synchronized (self) {
        if (![result isKindOfClass:SNClassificationResult.class] || self.count >= self.capacity) {
            self.failed = YES;
            return;
        }
        SNClassificationResult *r = (SNClassificationResult *)result;
        NSDictionary<NSString *, NSNumber *> *categories = mixless_label_categories();
        double voice = 0.;
        double acoustic = 0.;
        double ambient = 0.;
        // Exact human-voice labels exclude singing bowls and bird vocalizations.
        // Simultaneously read organic band/acoustic and ambient/sustained classes
        // from the same CoreML SoundAnalysis pass at zero extra inference cost.
        for (SNClassification *c in r.classifications) {
            double p = c.confidence;
            if (p <= 0.005) continue;
            NSNumber *cat = categories[c.identifier];
            if (!cat) continue;
            switch (cat.intValue) {
                case 1:
                    voice = fmax(voice, p);
                    break;
                case 2:
                    voice = fmax(voice, p * 0.72);
                    ambient = fmax(ambient, p * 0.55);
                    break;
                case 3:
                    acoustic = fmax(acoustic, p);
                    break;
                case 4:
                    ambient = fmax(ambient, p);
                    break;
                default:
                    break;
            }
        }
        // Emit low scores as well. Coverage accounting must distinguish a
        // completed negative prediction from a missing/failed model window.
        // Rust never uses a low voice score to clear the DSP foreground risk.
        double start = CMTimeGetSeconds(r.timeRange.start);
        double end = CMTimeGetSeconds(CMTimeRangeGetEnd(r.timeRange));
        if (!isfinite(start) || !isfinite(end) || !isfinite(voice) ||
            !isfinite(acoustic) || !isfinite(ambient) || start < 0. || end <= start) {
            self.failed = YES;
            return;
        }
        self.output[self.count++] = (MixlessVoiceInterval){
            start,
            end,
            fmin(1., fmax(0., voice)),
            fmin(1., fmax(0., acoustic)),
            fmin(1., fmax(0., ambient))
        };
    }
}
- (void)request:(id<SNRequest>)request didFailWithError:(NSError *)error {
    @synchronized (self) { self.failed = YES; }
}
- (void)requestDidComplete:(id<SNRequest>)request {}
@end

// Count, -1 unavailable/failed, -2 budget exhausted. Deadline checks happen
// between half-second buffers, not by preempting execution inside Core ML.
int32_t mixless_voice_analyze(const float *stereo, size_t frames, uint32_t sr,
                             MixlessVoiceInterval *output, uint32_t capacity,
                             double budget_seconds) {
    if (!stereo || !output || !frames || !sr || !capacity || budget_seconds <= 0.) return -1;
    @autoreleasepool {
        SNAudioStreamAnalyzer *analyzer = nil;
        @try {
            if (@available(macOS 12.0, *)) {
                double deadline = NSProcessInfo.processInfo.systemUptime + budget_seconds;
                NSError *error = nil;
                SNClassifySoundRequest *request = [[SNClassifySoundRequest alloc]
                    initWithClassifierIdentifier:SNClassifierIdentifierVersion1 error:&error];
                if (!request) return -1;
                request.overlapFactor = 0.5;
                request.windowDuration = CMTimeMakeWithSeconds(1.5, 48000);
                AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:sr channels:1];
                analyzer = [[SNAudioStreamAnalyzer alloc] initWithFormat:format];
                MixlessVoiceObserver *observer = [MixlessVoiceObserver new];
                observer.output = output; observer.capacity = capacity;
                if (![analyzer addRequest:request withObserver:observer error:&error]) return -1;
                uint32_t chunk = (sr + 1) / 2;
                AVAudioPCMBuffer *buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:chunk];
                if (!buffer || !buffer.floatChannelData) return -1;
                int32_t status = 0;
                for (size_t offset = 0; offset < frames; offset += chunk) {
                    @autoreleasepool {
                        if (NSProcessInfo.processInfo.systemUptime >= deadline) { status = -2; break; }
                        uint32_t count = (uint32_t)MIN((size_t)chunk, frames-offset);
                        buffer.frameLength = count;
                        float *mono = buffer.floatChannelData[0];
                        double left = 0., right = 0., combined = 0.;
                        for (uint32_t j = 0; j < count; j++) {
                            float l = stereo[2*(offset+j)], r = stereo[2*(offset+j)+1];
                            mono[j] = (l+r)*0.5f;
                            left += l*l; right += r*r; combined += mono[j]*mono[j];
                        }
                        if (combined < fmax(left,right)*0.01) {
                            size_t channel = left >= right ? 0 : 1;
                            for (uint32_t j=0; j<count; j++) mono[j]=stereo[2*(offset+j)+channel];
                        }
                        [analyzer analyzeAudioBuffer:buffer atAudioFramePosition:(AVAudioFramePosition)offset];
                    }
                }
                if (status == 0) [analyzer completeAnalysis];
                [analyzer removeAllRequests];
                @synchronized (observer) {
                    if (observer.failed) return -1;
                    if (NSProcessInfo.processInfo.systemUptime > deadline) return -2;
                    return status < 0 ? status : (int32_t)observer.count;
                }
            }
            return -1;
        } @catch (NSException *exception) {
            return -1;
        } @finally {
            // No callbacks may outlive the caller-owned Rust output buffer.
            [analyzer removeAllRequests];
        }
    }
}
