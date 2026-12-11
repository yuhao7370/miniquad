#import <GLKit/GLKit.h>
#import <OpenGLES/ES3/gl.h>
#import <OpenGLES/ES2/glext.h>
#import <CoreVideo/CoreVideo.h>
#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>
#import <objc/runtime.h>

// The GL and Metal textures reference the same IOSurface-backed pixel buffer.
@interface MQGLFrameSlot : NSObject {
  @public
    EAGLContext *context;
    GLuint framebuffer, depth;
    CVPixelBufferRef pixels;
    CVOpenGLESTextureRef glTexture;
    CVMetalTextureRef metalTexture;
    id<MTLCommandBuffer> inFlight;
}
@end
@implementation MQGLFrameSlot
- (void)dealloc {
    EAGLContext *previous = EAGLContext.currentContext;
    if ((framebuffer || depth) &&
        (previous == context || [EAGLContext setCurrentContext:context])) {
        glDeleteFramebuffers(1, &framebuffer);
        glDeleteRenderbuffers(1, &depth);
        if (previous != context)
            [EAGLContext setCurrentContext:previous];
    }
    if (glTexture)
        CFRelease(glTexture);
    if (metalTexture)
        CFRelease(metalTexture);
    if (pixels)
        CFRelease(pixels);
}
@end

@interface MQGLPresenter : NSObject {
  @public
    CAMetalLayer *layer;
    id<MTLCommandQueue> queue;
    CVOpenGLESTextureCacheRef glCache;
    CVMetalTextureCacheRef metalCache;
    MQGLFrameSlot *slots[3];
    MQGLFrameSlot *current;
    unsigned cursor;
}
@end
@implementation MQGLPresenter
- (instancetype)initWithView:(GLKView *)view {
    if (!(self = [super init]))
        return nil;
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    queue = [device newCommandQueue];
    if (!queue || CVOpenGLESTextureCacheCreate(NULL, NULL, view.context, NULL, &glCache) ||
        CVMetalTextureCacheCreate(NULL, NULL, device, NULL, &metalCache))
        return nil;
    layer = [CAMetalLayer layer];
    layer.device = device;
    layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
    layer.framebufferOnly = NO; // The final transfer uses a Metal blit encoder.
    layer.opaque = YES;
    // CAMetalLayer defaults to three drawables.
    // GL's first texture row is the bottom row on screen.
    layer.transform = CATransform3DMakeScale(1, -1, 1);
    [view.layer addSublayer:layer];
    return self;
}
- (void)dealloc {
    [layer removeFromSuperlayer];
    if (glCache)
        CFRelease(glCache);
    if (metalCache)
        CFRelease(metalCache);
}
- (MQGLFrameSlot *)newSlotWidth:(int)w height:(int)h {
    MQGLFrameSlot *s = [MQGLFrameSlot new];
    s->context = EAGLContext.currentContext;
    NSDictionary *attrs = @{
        (id)kCVPixelBufferIOSurfacePropertiesKey : @{},
        (id)kCVPixelBufferMetalCompatibilityKey : @YES,
        (id)kCVPixelBufferOpenGLESCompatibilityKey : @YES
    };
    GLint savedTexture, savedRenderbuffer, savedFB;
    glGetIntegerv(GL_TEXTURE_BINDING_2D, &savedTexture);
    glGetIntegerv(GL_RENDERBUFFER_BINDING, &savedRenderbuffer);
    glGetIntegerv(GL_FRAMEBUFFER_BINDING, &savedFB);
    if (CVPixelBufferCreate(NULL, w, h, kCVPixelFormatType_32BGRA, (__bridge CFDictionaryRef)attrs,
                            &s->pixels) ||
        CVOpenGLESTextureCacheCreateTextureFromImage(NULL, glCache, s->pixels, NULL, GL_TEXTURE_2D,
                                                     GL_RGBA, w, h, GL_BGRA, GL_UNSIGNED_BYTE, 0,
                                                     &s->glTexture) ||
        CVMetalTextureCacheCreateTextureFromImage(NULL, metalCache, s->pixels, NULL,
                                                  MTLPixelFormatBGRA8Unorm, w, h, 0,
                                                  &s->metalTexture)) {
        glBindTexture(GL_TEXTURE_2D, savedTexture);
        return nil;
    }
    GLuint color = CVOpenGLESTextureGetName(s->glTexture);
    glBindTexture(GL_TEXTURE_2D, color);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glGenFramebuffers(1, &s->framebuffer);
    glBindFramebuffer(GL_FRAMEBUFFER, s->framebuffer);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, color, 0);
    glGenRenderbuffers(1, &s->depth);
    glBindRenderbuffer(GL_RENDERBUFFER, s->depth);
    glRenderbufferStorage(GL_RENDERBUFFER, GL_DEPTH_COMPONENT24, w, h);
    glFramebufferRenderbuffer(GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_RENDERBUFFER, s->depth);
    BOOL valid = glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
    glBindTexture(GL_TEXTURE_2D, savedTexture);
    glBindRenderbuffer(GL_RENDERBUFFER, savedRenderbuffer);
    glBindFramebuffer(GL_FRAMEBUFFER, savedFB);
    return valid ? s : nil;
}
@end

static char presenterKey;

int mq_supports_presenter(UIWindow *window) {
    if ([NSProcessInfo.processInfo
            isOperatingSystemAtLeastVersion:(NSOperatingSystemVersion){15, 0, 0}]) {
        return UIDevice.currentDevice.userInterfaceIdiom == UIUserInterfaceIdiomPhone &&
               window.screen.maximumFramesPerSecond > 60 &&
               [[NSBundle.mainBundle
                   objectForInfoDictionaryKey:@"CADisableMinimumFrameDurationOnPhone"] boolValue];
    }
    return 0;
}

// 1: ready, 0: transient skip, -1: use GLKit.
int mq_begin_frame(GLKView *view, float scale, GLuint *fbo, int *width, int *height) {
    if (![EAGLContext setCurrentContext:view.context])
        return 0;
    CGFloat density = view.contentScaleFactor * scale;
    CGSize size = view.bounds.size;
    int w = (int)lround(size.width * density), h = (int)lround(size.height * density);
    if (w < 1 || h < 1 || !view.window)
        return 0;
    MQGLPresenter *p = objc_getAssociatedObject(view, &presenterKey);
    if (!p) {
        if (view.context.API != kEAGLRenderingAPIOpenGLES3)
            return -1;
        p = [[MQGLPresenter alloc] initWithView:view];
        objc_setAssociatedObject(view, &presenterKey, p, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    }
    if (p) {
        if (!CGSizeEqualToSize(p->layer.bounds.size, size) ||
            !CGSizeEqualToSize(p->layer.drawableSize, CGSizeMake(w, h))) {
            [CATransaction begin];
            [CATransaction setDisableActions:YES];
            p->layer.bounds = (CGRect){CGPointZero, size};
            p->layer.position = CGPointMake(CGRectGetMidX(view.bounds), CGRectGetMidY(view.bounds));
            p->layer.drawableSize = CGSizeMake(w, h);
            [CATransaction commit];
        }
        for (int i = 0; i < 3; i++) {
            unsigned index = (p->cursor + i) % 3;
            MQGLFrameSlot *s = p->slots[index];
            if (s && s->inFlight.status == MTLCommandBufferStatusError)
                goto fallback;
            if (s && s->inFlight && s->inFlight.status < MTLCommandBufferStatusCompleted)
                continue;
            if (!s || CVPixelBufferGetWidth(s->pixels) != (size_t)w ||
                CVPixelBufferGetHeight(s->pixels) != (size_t)h) {
                s = [p newSlotWidth:w height:h];
                if (!s)
                    goto fallback;
                p->slots[index] = s;
            }
            s->inFlight = nil;
            p->current = s;
            p->cursor = (index + 1) % 3;
            *fbo = s->framebuffer;
            *width = w;
            *height = h;
            glBindFramebuffer(GL_FRAMEBUFFER, *fbo);
            return 1;
        }
        return 0;
    }
fallback:
    if (p)
        [p->layer removeFromSuperlayer];
    objc_setAssociatedObject(view, &presenterKey, nil, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    fprintf(stderr, "[present] shared surface unavailable; using GLKit\n");
    return -1;
}

void mq_present_frame(GLKView *view) {
    MQGLPresenter *p = objc_getAssociatedObject(view, &presenterKey);
    MQGLFrameSlot *s = p->current;
    // GL and Metal have separate queues. Complete writes before Metal reads this slot.
    glFinish();
    id<CAMetalDrawable> drawable = [p->layer nextDrawable];
    if (!drawable)
        return;
    id<MTLCommandBuffer> cmd = [p->queue commandBuffer];
    id<MTLBlitCommandEncoder> blit = [cmd blitCommandEncoder];
    id<MTLTexture> src = CVMetalTextureGetTexture(s->metalTexture);
    if (!blit || src.width != drawable.texture.width || src.height != drawable.texture.height) {
        [blit endEncoding];
        return;
    }
    [blit copyFromTexture:src
              sourceSlice:0
              sourceLevel:0
             sourceOrigin:MTLOriginMake(0, 0, 0)
               sourceSize:MTLSizeMake(src.width, src.height, 1)
                toTexture:drawable.texture
         destinationSlice:0
         destinationLevel:0
        destinationOrigin:MTLOriginMake(0, 0, 0)];
    [blit endEncoding];
    [cmd presentDrawable:drawable];
    s->inFlight = cmd;
    [cmd commit];
}

GLuint mq_current_gl_framebuffer(void) {
    GLint fb = 0;
    glGetIntegerv(GL_FRAMEBUFFER_BINDING, &fb);
    return (GLuint)fb;
}
