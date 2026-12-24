package com.cyberlink.photodirector.jniproxy;

/** PhotoDirector 原版 libCommon.so 中 CImageBuffer 的最小 SWIG 封装。 */
public class CImageBuffer {
    private long ptr;

    public CImageBuffer() {
        this.ptr = CommonJNI.new_CImageBuffer__SWIG_1();
    }

    static long F(CImageBuffer buf) {
        return buf == null ? 0L : buf.ptr;
    }

    public boolean n(long width, long height, long channel) {
        return CommonJNI.CImageBuffer_CreateBuffer(ptr, this, width, height, channel);
    }

    public boolean d(Object bitmap) {
        return CommonJNI.CImageBuffer_AttachAndroidBitmap(ptr, this, bitmap);
    }

    /** 原版 CImageBuffer.l()：单通道 ALPHA_8 输出 */
    public boolean l(Object bitmap) {
        return CommonJNI.CImageBuffer_CopyToAndroidAlphaBitmap(ptr, this, bitmap);
    }

    /** 原版 CImageBuffer.m()：完整位图输出 */
    public boolean m(Object bitmap) {
        return CommonJNI.CImageBuffer_CopyToAndroidBitmap(ptr, this, bitmap);
    }

    public synchronized void a() {
        long p = ptr;
        if (p != 0L) {
            ptr = 0L;
            CommonJNI.delete_CImageBuffer(p);
        }
    }

    protected void finalize() {
        a();
    }
}
