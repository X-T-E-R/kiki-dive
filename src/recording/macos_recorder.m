// Independent operator capture. Only the screen output is registered with SCK.
#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#include <stdbool.h>
#include <unistd.h>

enum { DDOK, DDUnavailable, DDPermission, DDEncoder, DDIO, DDDiskFull };

static int writerError(NSError *error) {
    if ([error.domain isEqualToString:AVFoundationErrorDomain] && error.code == AVErrorDiskFull)
        return DDDiskFull;
    if ([error.domain isEqualToString:NSCocoaErrorDomain]) {
        if (error.code == NSFileWriteOutOfSpaceError) return DDDiskFull;
        return DDIO;
    }
    return DDEncoder;
}

static bool waitFor(dispatch_semaphore_t signal, int seconds) {
    return dispatch_semaphore_wait(signal, dispatch_time(DISPATCH_TIME_NOW,
                                                       (int64_t)seconds * NSEC_PER_SEC)) == 0;
}

static CMTime hostTime(void) {
    return CMClockGetTime(CMClockGetHostTimeClock());
}

int dd_recorder_probe(void) {
    if (@available(macOS 12.3, *)) {
        return CGPreflightScreenCaptureAccess() ? DDOK : DDPermission;
    }
    return DDUnavailable;
}

// The only creation site is gated on 12.3. This delegate is never instantiated
// on 11.x, where the weak-linked ScreenCaptureKit classes are absent.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"

@interface DDRecorder : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    dispatch_queue_t queue;
    int failure;
    CMTime origin;
@private
    SCStream *_stream;
    VTCompressionSessionRef _encoder;
    CVPixelBufferRef _black, _lastFrame;
    CMTime _lastPTS, _resumed;
    BOOL _protected, _stopping;
    NSURL *_movieURL, *_videoURL, *_audioURL;
    AVAssetWriter *_video, *_audio;
    AVAssetWriterInput *_videoInput, *_audioInput;
    CMAudioFormatDescriptionRef _pcmFormat;
    CMTime _audioOffset;
}
- (int)start:(NSURL *)url display:(CGDirectDisplayID)displayID excluded:(const uint32_t *)ids
       count:(size_t)count protected:(BOOL)masked hardware:(int *)hardware;
- (void)setProtected:(BOOL)masked;
- (void)appendPCM:(const int16_t *)pcm count:(size_t)count at:(CMTime)time;
- (int)stop:(bool *)hasAudio;
@end

@implementation DDRecorder

- (void)dealloc {
    if (_black) CVPixelBufferRelease(_black);
    if (_lastFrame) CVPixelBufferRelease(_lastFrame);
    if (_pcmFormat) CFRelease(_pcmFormat);
    if (_encoder) {
        VTCompressionSessionInvalidate(_encoder);
        CFRelease(_encoder);
    }
}

- (void)removeSidecars {
    NSFileManager *files = NSFileManager.defaultManager;
    if (_videoURL) [files removeItemAtURL:_videoURL error:NULL];
    if (_audioURL) [files removeItemAtURL:_audioURL error:NULL];
}

- (BOOL)configureEncoder:(SCStreamConfiguration *)config hardware:(int *)hardware {
    // Allow (but don't require) hardware. Query the actual selected encoder.
    NSDictionary *options = @{
        (__bridge NSString *)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: @YES
    };
    NSDictionary *attributes = @{(__bridge NSString *)kCVPixelBufferPixelFormatTypeKey:
                                    @(kCVPixelFormatType_32BGRA)};
    if (VTCompressionSessionCreate(NULL, (int32_t)config.width, (int32_t)config.height,
                                   kCMVideoCodecType_H264, (__bridge CFDictionaryRef)options,
                                   (__bridge CFDictionaryRef)attributes, NULL, NULL, NULL,
                                   &_encoder) != noErr) return NO;
    VTSessionSetProperty(_encoder, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(_encoder, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(_encoder, kVTCompressionPropertyKey_ExpectedFrameRate, (__bridge CFNumberRef)@30);
    VTSessionSetProperty(_encoder, kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFNumberRef)@60);
    if (VTCompressionSessionPrepareToEncodeFrames(_encoder) != noErr) return NO;
    CFTypeRef used = NULL;
    if (VTSessionCopyProperty(_encoder, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                              NULL, &used) == noErr && used) {
        *hardware = CFBooleanGetValue((CFBooleanRef)used) ? 1 : 0;
        CFRelease(used);
    }

    if (CVPixelBufferCreate(NULL, config.width, config.height, kCVPixelFormatType_32BGRA,
                            NULL, &_black) != kCVReturnSuccess) return NO;
    if (CVPixelBufferLockBaseAddress(_black, 0) != kCVReturnSuccess) return NO;
    uint32_t *pixels = CVPixelBufferGetBaseAddress(_black);
    size_t words = CVPixelBufferGetBytesPerRow(_black) * config.height / sizeof(*pixels);
    for (size_t i = 0; i < words; ++i) pixels[i] = 0xff000000;
    CVPixelBufferUnlockBaseAddress(_black, 0);
    return YES;
}

- (int)start:(NSURL *)url display:(CGDirectDisplayID)displayID excluded:(const uint32_t *)ids
       count:(size_t)count protected:(BOOL)masked hardware:(int *)hardware {
    dispatch_semaphore_t listed = dispatch_semaphore_create(0);
    __block SCShareableContent *content = nil;
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:NO
        completionHandler:^(SCShareableContent *value, NSError *error) {
            content = error ? nil : value;
            dispatch_semaphore_signal(listed);
        }];
    if (!waitFor(listed, 5) || !content)
        return CGPreflightScreenCaptureAccess() ? DDUnavailable : DDPermission;
    if (!displayID) displayID = CGMainDisplayID();
    SCDisplay *display = nil;
    for (SCDisplay *candidate in content.displays) {
        if (candidate.displayID == displayID) { display = candidate; break; }
    }
    if (!display) return DDUnavailable;

    NSMutableArray<SCWindow *> *windows = [NSMutableArray array];
    if (ids) {
        // Include ordered-out panels as well, e.g. the REC chip in tray-only mode.
        for (SCWindow *window in content.windows) {
            BOOL hud = window.owningApplication.processID == getpid();
            for (size_t i = 0; i < count; ++i)
                hud |= ids[i] != 0 && ids[i] == window.windowID;
            if (hud) [windows addObject:window];
        }
    }
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:windows];
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    double width = display.width, height = display.height;
    if (@available(macOS 14.0, *)) {
        width = filter.contentRect.size.width * filter.pointPixelScale;
        height = filter.contentRect.size.height * filter.pointPixelScale;
    }
    // Fit Retina displays into a 4K H.264 frame, preserving aspect and even dimensions.
    double scale = MIN(1.0, MIN(3840.0 / width, 2160.0 / height));
    config.width = (size_t)(width * scale) & ~(size_t)1;
    config.height = (size_t)(height * scale) & ~(size_t)1;
    config.pixelFormat = kCVPixelFormatType_32BGRA;
    config.minimumFrameInterval = CMTimeMake(1, 30);
    config.queueDepth = 5;
    config.showsCursor = YES;
    if (@available(macOS 13.0, *)) config.capturesAudio = NO;
    if (![self configureEncoder:config hardware:hardware]) return DDEncoder;

    _movieURL = url;
    _videoURL = [url URLByAppendingPathExtension:@"video.mp4"];
    _audioURL = [url URLByAppendingPathExtension:@"audio.m4a"];
    _video = [[AVAssetWriter alloc] initWithURL:_videoURL fileType:AVFileTypeMPEG4 error:NULL];
    if (!_video) return DDIO;
    _protected = masked;
    _lastPTS = kCMTimeInvalid;
    _resumed = kCMTimeZero;
    queue = dispatch_queue_create("deskdive.recording.media", DISPATCH_QUEUE_SERIAL);
    _stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    if (![_stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:NULL]) {
        _stream = nil;
        return DDUnavailable;
    }

    dispatch_semaphore_t started = dispatch_semaphore_create(0);
    __block NSError *startError = nil;
    origin = hostTime();
    [_stream startCaptureWithCompletionHandler:^(NSError *error) {
        startError = error;
        dispatch_semaphore_signal(started);
    }];
    if (!waitFor(started, 5) || startError)
        return CGPreflightScreenCaptureAccess() ? DDUnavailable : DDPermission;
    return DDOK;
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    dispatch_async(queue, ^{
        if (!self->_stopping) self->failure = CGPreflightScreenCaptureAccess() ? DDUnavailable : DDPermission;
    });
}

- (int)currentError {
    if (_video.status == AVAssetWriterStatusFailed) return writerError(_video.error);
    if (_audio.status == AVAssetWriterStatusFailed) return writerError(_audio.error);
    return failure;
}

// Use the encoder's actual SPS/PPS as the format hint for MP4 passthrough.
- (void)appendH264:(CMSampleBufferRef)sample {
    if (!_videoInput) {
        _videoInput = [AVAssetWriterInput assetWriterInputWithMediaType:AVMediaTypeVideo
            outputSettings:nil sourceFormatHint:CMSampleBufferGetFormatDescription(sample)];
        _videoInput.expectsMediaDataInRealTime = YES;
        if (![_video canAddInput:_videoInput]) { failure = DDEncoder; return; }
        [_video addInput:_videoInput];
        if (![_video startWriting]) { failure = writerError(_video.error); return; }
        [_video startSessionAtSourceTime:kCMTimeZero];
    }
    if (_video.status == AVAssetWriterStatusWriting && ![_videoInput appendSampleBuffer:sample])
        failure = writerError(_video.error);
}

- (void)encode:(CVPixelBufferRef)pixels at:(CMTime)pts keyFrame:(BOOL)keyFrame {
    if (!pixels || (CMTIME_IS_VALID(_lastPTS) && CMTimeCompare(pts, _lastPTS) <= 0)) return;
    if (!CMTIME_IS_VALID(_lastPTS)) pts = kCMTimeZero;
    _lastPTS = pts;
    CVPixelBufferRetain(pixels);
    if (_lastFrame) CVPixelBufferRelease(_lastFrame);
    _lastFrame = pixels;
    NSDictionary *options = keyFrame ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES} : nil;
    OSStatus result = VTCompressionSessionEncodeFrameWithOutputHandler(
        _encoder, pixels, pts, kCMTimeInvalid, (__bridge CFDictionaryRef)options, NULL,
        ^(OSStatus status, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
            if (sample) CFRetain(sample);
            dispatch_async(self->queue, ^{
                if (status != noErr || (keyFrame && (flags & kVTEncodeInfo_FrameDropped)))
                    self->failure = DDEncoder;
                else if (sample) [self appendH264:sample];
                if (sample) CFRelease(sample);
            });
        });
    if (result != noErr) failure = DDEncoder;
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        if (_stopping || failure || type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
        NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
        NSNumber *status = attachments.firstObject[SCStreamFrameInfoStatus];
        if (!status || status.integerValue != SCFrameStatusComplete) return;
        CMTime pts = CMTimeSubtract(CMSampleBufferGetPresentationTimeStamp(sample), origin);
        if (CMTimeCompare(pts, _resumed) < 0) return;
        if (!_protected && _videoInput && !_videoInput.readyForMoreMediaData) return;
        [self encode:_protected ? _black : CMSampleBufferGetImageBuffer(sample) at:pts keyFrame:NO];
    }
}

- (void)setProtected:(BOOL)masked {
    _protected = masked;
    CMTime now = CMTimeSubtract(hostTime(), origin);
    // SCK may send no frames at all for a static screen.
    if (masked) [self encode:_black at:now keyFrame:YES];
    else _resumed = now;
}

- (BOOL)startAudioAt:(CMTime)pts {
    AudioStreamBasicDescription format = {
        .mSampleRate = 48000, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kLinearPCMFormatFlagIsSignedInteger | kLinearPCMFormatFlagIsPacked,
        .mBytesPerPacket = 2, .mFramesPerPacket = 1, .mBytesPerFrame = 2,
        .mChannelsPerFrame = 1, .mBitsPerChannel = 16,
    };
    if (CMAudioFormatDescriptionCreate(NULL, &format, 0, NULL, 0, NULL, NULL, &_pcmFormat) != noErr)
        return NO;
    _audio = [[AVAssetWriter alloc] initWithURL:_audioURL fileType:AVFileTypeAppleM4A error:NULL];
    if (!_audio) { failure = DDIO; return NO; }
    NSDictionary *settings = @{AVFormatIDKey: @(kAudioFormatMPEG4AAC), AVSampleRateKey: @48000,
                               AVNumberOfChannelsKey: @1, AVEncoderBitRateKey: @96000};
    _audioInput = [AVAssetWriterInput assetWriterInputWithMediaType:AVMediaTypeAudio
        outputSettings:settings sourceFormatHint:_pcmFormat];
    _audioInput.expectsMediaDataInRealTime = YES;
    if (![_audio canAddInput:_audioInput]) return NO;
    [_audio addInput:_audioInput];
    if (![_audio startWriting]) return NO;
    _audioOffset = pts;
    [_audio startSessionAtSourceTime:pts];
    return YES;
}

- (void)appendPCM:(const int16_t *)pcm count:(size_t)count at:(CMTime)time {
    if (_stopping || failure || !count || (_protected && !_audio)) return;
    if (!_audio && ![self startAudioAt:time]) {
        if (!failure) failure = writerError(_audio.error);
        return;
    }
    CMBlockBufferRef block = NULL;
    CMSampleBufferRef sample = NULL;
    size_t bytes = count * sizeof(*pcm);
    OSStatus status = CMBlockBufferCreateWithMemoryBlock(NULL, NULL, bytes, kCFAllocatorDefault,
                                                         NULL, 0, bytes, 0, &block);
    if (status == noErr) {
        status = _protected ? CMBlockBufferFillDataBytes(0, block, 0, bytes)
                            : CMBlockBufferReplaceDataBytes(pcm, block, 0, bytes);
    }
    if (status == noErr) {
        status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            NULL, block, _pcmFormat, (CMItemCount)count, time, NULL, &sample);
    }
    if (status != noErr || ![_audioInput appendSampleBuffer:sample])
        failure = writerError(_audio.error);
    if (sample) CFRelease(sample);
    if (block) CFRelease(block);
}

- (int)finishWriter:(AVAssetWriter *)writer {
    if (writer.status != AVAssetWriterStatusWriting) return writerError(writer.error);
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    [writer finishWritingWithCompletionHandler:^{ dispatch_semaphore_signal(done); }];
    if (!waitFor(done, 10)) {
        [writer cancelWriting];
        return DDEncoder;
    }
    return writer.status == AVAssetWriterStatusCompleted ? DDOK : writerError(writer.error);
}

- (int)mux {
    AVURLAsset *video = [AVURLAsset URLAssetWithURL:_videoURL options:nil];
    AVURLAsset *audio = [AVURLAsset URLAssetWithURL:_audioURL options:nil];
    AVAssetTrack *picture = [video tracksWithMediaType:AVMediaTypeVideo].firstObject;
    AVAssetTrack *sound = [audio tracksWithMediaType:AVMediaTypeAudio].firstObject;
    if (!picture || !sound) return DDEncoder;
    AVMutableComposition *composition = [AVMutableComposition composition];
    AVMutableCompositionTrack *v = [composition addMutableTrackWithMediaType:AVMediaTypeVideo
                                                       preferredTrackID:kCMPersistentTrackID_Invalid];
    AVMutableCompositionTrack *a = [composition addMutableTrackWithMediaType:AVMediaTypeAudio
                                                       preferredTrackID:kCMPersistentTrackID_Invalid];
    if (![v insertTimeRange:picture.timeRange ofTrack:picture atTime:kCMTimeZero error:NULL])
        return DDEncoder;
    // startSession maps the first AAC sample to m4a time zero. Restore its
    // video-relative offset exactly once and trim any trailing AAC padding.
    CMTimeRange range = sound.timeRange;
    range.duration = CMTimeMinimum(range.duration, CMTimeSubtract(picture.timeRange.duration, _audioOffset));
    if (CMTimeCompare(range.duration, kCMTimeZero) <= 0 ||
        ![a insertTimeRange:range ofTrack:sound atTime:_audioOffset error:NULL]) return DDEncoder;
    AVAssetExportSession *exporter = [[AVAssetExportSession alloc]
        initWithAsset:composition presetName:AVAssetExportPresetPassthrough];
    if (!exporter) return DDEncoder;
    exporter.outputURL = _movieURL;
    exporter.outputFileType = AVFileTypeMPEG4;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    [exporter exportAsynchronouslyWithCompletionHandler:^{ dispatch_semaphore_signal(done); }];
    if (!waitFor(done, 60)) {
        [exporter cancelExport];
        return DDIO;
    }
    return exporter.status == AVAssetExportSessionStatusCompleted ? DDOK : writerError(exporter.error);
}

// Called outside the media queue. Only ARC-owned objects cross asynchronous
// completion boundaries, including when the OS delivers a late completion.
- (int)closeCapture:(BOOL)finish {
    __block CMTime end;
    dispatch_sync(queue, ^{
        self->_stopping = YES;
        end = CMTimeSubtract(hostTime(), self->origin);
        // Extend the final image through any SCK idle interval.
        if (finish && self->_lastFrame && !self->failure) {
            [self encode:self->_lastFrame at:end keyFrame:NO];
        }
    });
    dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
    __block NSError *stopError = nil;
    [_stream stopCaptureWithCompletionHandler:^(NSError *error) {
        stopError = error;
        dispatch_semaphore_signal(stopped);
    }];
    BOOL stoppedCleanly = waitFor(stopped, 4) && !stopError;
    [_stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:NULL];
    _stream = nil;
    OSStatus flushed = VTCompressionSessionCompleteFrames(_encoder, kCMTimeInvalid);
    VTCompressionSessionInvalidate(_encoder);
    CFRelease(_encoder);
    _encoder = NULL;
    // CompleteFrames has returned all encoder callbacks. Drain their queued
    // samples before marking either input finished.
    dispatch_sync(queue, ^{
        if (self->_video.status == AVAssetWriterStatusWriting) {
            [self->_video endSessionAtSourceTime:CMTimeAdd(end, CMTimeMake(1, 600))];
            [self->_videoInput markAsFinished];
        }
        if (self->_audio.status == AVAssetWriterStatusWriting) [self->_audioInput markAsFinished];
    });
    if (failure) return failure;
    if (flushed != noErr) return DDEncoder;
    return stoppedCleanly ? DDOK : DDUnavailable;
}

- (void)abortStart {
    if (_stream && queue) [self closeCapture:NO];
    if (_video.status == AVAssetWriterStatusWriting) [_video cancelWriting];
    [self removeSidecars];
}

- (int)stop:(bool *)hasAudio {
    int result = [self closeCapture:YES];
    int videoError = [self finishWriter:_video];
    int audioError = _audio ? [self finishWriter:_audio] : DDOK;
    if (videoError) {
        [self removeSidecars];
        return result ?: videoError;
    }
    NSFileManager *files = NSFileManager.defaultManager;
    if (_audio && !audioError) {
        audioError = [self mux];
        if (audioError) [files removeItemAtURL:_movieURL error:NULL];
        else *hasAudio = true;
    }
    // A failed audio export can still leave a valid video. Report the error
    // while allowing the controller to publish that artifact.
    if (!*hasAudio && ![files moveItemAtURL:_videoURL toURL:_movieURL error:NULL]) result = DDIO;
    [self removeSidecars];
    return result ?: audioError;
}
@end

int dd_recorder_start(const char *path, uint32_t display, const uint32_t *excluded, size_t count,
                      bool protected, void **handle, int *hardware, uint64_t *elapsedNS) {
    @autoreleasepool {
        int code = dd_recorder_probe();
        if (code != DDOK) return code;
        if (@available(macOS 12.3, *)) {
            NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
            DDRecorder *recorder = [DDRecorder new];
            code = [recorder start:url display:display excluded:excluded count:count
                         protected:protected hardware:hardware];
            if (code != DDOK) {
                [recorder abortStart];
                return code;
            }
            *elapsedNS = CMTimeConvertScale(CMTimeSubtract(hostTime(), recorder->origin),
                                            NSEC_PER_SEC, kCMTimeRoundingMethod_Default).value;
            *handle = (__bridge_retained void *)recorder;
            return DDOK;
        }
        return DDUnavailable;
    }
}

void dd_recorder_set_protected(void *handle, bool protected) {
    @autoreleasepool {
        DDRecorder *recorder = (__bridge DDRecorder *)handle;
        dispatch_sync(recorder->queue, ^{ [recorder setProtected:protected]; });
    }
}

void dd_recorder_audio(void *handle, uint64_t start, const int16_t *pcm, size_t count) {
    @autoreleasepool {
        DDRecorder *recorder = (__bridge DDRecorder *)handle;
        dispatch_sync(recorder->queue, ^{
            [recorder appendPCM:pcm count:count at:CMTimeMake((int64_t)start, 48000)];
        });
    }
}

int dd_recorder_error(void *handle) {
    @autoreleasepool {
        DDRecorder *recorder = (__bridge DDRecorder *)handle;
        __block int code;
        dispatch_sync(recorder->queue, ^{ code = [recorder currentError]; });
        return code;
    }
}

int dd_recorder_stop(void *handle, bool *hasAudio) {
    @autoreleasepool {
        DDRecorder *recorder = (__bridge_transfer DDRecorder *)handle;
        *hasAudio = false;
        return [recorder stop:hasAudio];
    }
}
#pragma clang diagnostic pop
