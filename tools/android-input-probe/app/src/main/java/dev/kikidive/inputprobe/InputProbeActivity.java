package dev.kikidive.inputprobe;

import android.app.Activity;
import android.content.Context;
import android.content.res.Configuration;
import android.graphics.Color;
import android.graphics.Typeface;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.util.DisplayMetrics;
import android.util.Log;
import android.util.TypedValue;
import android.view.Display;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.View;
import android.view.ViewGroup;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.io.Writer;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.util.Locale;

/**
 * Receiving-end touch/text probe fixture for Android/ADB/UHID verification (M2/M3/M6).
 *
 * Every MotionEvent delivered to this Activity is observed in dispatchTouchEvent and appended
 * as one JSONL record to getExternalFilesDir(null)/probe_events.jsonl (falling back to
 * getFilesDir()) and mirrored to Log.i("KikiInputProbe", ...). All values are read from the
 * receiving MotionEvent/View state; nothing here consumes a sender request body.
 *
 * UI pages (top bar switches between them):
 *   0 九宫格  full-content 3x3 grid, per-cell hit counters + last raw coordinates
 *   1 列表    scrollable list; realtime scrollY plus coast delta measured 300 ms after UP
 *   2 输入    plain multiline EditText, UTF-8 byte count, paste/enter/submit counters
 * The top bar always shows an incrementing frame sequence badge (used to tell fresh frames
 * from stale ones) plus the last touch deviceId/displayId, scrollY, coast, pressure/size tags.
 */
public class InputProbeActivity extends Activity {
    private static final String TAG = "KikiInputProbe";
    private static final String LOG_FILE_NAME = "probe_events.jsonl";
    private static final long COAST_DELAY_MS = 300L;

    private static final int MODE_GRID = 0;
    private static final int MODE_LIST = 1;
    private static final int MODE_INPUT = 2;
    private static final String[] MODE_NAMES = {"grid", "list", "input"};
    private static final String[] MODE_LABELS = {"九宫格", "列表", "输入"};

    private static final int LIST_ROW_COUNT = 80;
    private static final int LIST_RESET_ROW = 20;

    private static final String[] PRESSURE_VALUES = {null, "128", "256", "512", "768", "1023"};
    private static final String[] SIZE_VALUES = {null, "W128", "W256", "W512", "W768", "H128", "H256", "H512", "H768"};

    private final Handler handler = new Handler(Looper.getMainLooper());
    private final Object logLock = new Object();

    private File logFile;
    private Writer logWriter;
    private String logPath = "(not opened yet)";

    private int frameSeq = 0;
    private boolean resumed = false;

    private int rotationDeg = 0;
    private int realWidth = 0;
    private int realHeight = 0;
    private int densityDpi = 0;
    private int fallbackDisplayId = -1;
    private Method motionEventDisplayIdMethod = null;
    private boolean motionEventDisplayIdChecked = false;

    private LinearLayout gridPage;
    private LinearLayout listPage;
    private LinearLayout inputPage;
    private LinearLayout contentContainer;
    private TextView frameBadge;
    private Button[] modeButtons = new Button[3];
    private Button clearButton;

    private final TextView[] gridCells = new TextView[9];
    private final int[] gridHits = new int[9];
    private final float[] gridLastRawX = new float[9];
    private final float[] gridLastRawY = new float[9];

    private ScrollView scrollView;
    private long lastScrollLogMs = 0L;
    private int lastLoggedScrollY = 0;
    private Integer lastCoastDelta = null;

    private KikiEditText editText;
    private int submitCount = 0;

    private Integer pressureLevel = null;
    private String sizeTag = null;
    private Button pressureCycleButton;
    private Button sizeCycleButton;
    private int pressureIndex = 0;
    private int sizeIndex = 0;

    private int mode = MODE_GRID;

    private int lastDeviceId = -1;
    private int lastSource = 0;
    private int lastDisplayId = -1;

    private int gestureSeq = 0;
    private boolean gestureStartedInScroll = false;
    private int gestureDownScrollY = 0;
    private long gestureDownTime = 0L;

    private final Runnable ticker = new Runnable() {
        @Override
        public void run() {
            if (!resumed) {
                return;
            }
            bumpFrame();
            handler.postDelayed(this, 250L);
        }
    };

    // ---------------------------------------------------------------------------------------
    // Lifecycle
    // ---------------------------------------------------------------------------------------

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        refreshDisplayInfo();
        openLogWriter();
        buildUi();
        updateTagButtons();
        updateModeButtons();
        applyModeVisibility();
        bumpFrame();
        writeMeta();
        emitState("created");
    }

    @Override
    protected void onResume() {
        super.onResume();
        resumed = true;
        bumpFrame();
        emitState("resume");
        handler.removeCallbacks(ticker);
        handler.postDelayed(ticker, 250L);
    }

    @Override
    protected void onPause() {
        resumed = false;
        handler.removeCallbacks(ticker);
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        handler.removeCallbacksAndMessages(null);
        synchronized (logLock) {
            if (logWriter != null) {
                try {
                    logWriter.close();
                } catch (IOException e) {
                    Log.w(TAG, "close log writer failed: " + e.getMessage());
                }
                logWriter = null;
            }
        }
        super.onDestroy();
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        refreshDisplayInfo();
        bumpFrame();
        emitState("configuration_changed");
    }

    // ---------------------------------------------------------------------------------------
    // Touch entry point: every MotionEvent is observed here before the view tree sees it.
    // ---------------------------------------------------------------------------------------

    @Override
    public boolean dispatchTouchEvent(MotionEvent ev) {
        int masked = ev.getActionMasked();
        lastDeviceId = ev.getDeviceId();
        lastSource = ev.getSource();
        lastDisplayId = displayIdOf(ev);

        writeEvent(buildTouchEventJson(ev));
        bumpFrame();

        if (masked == MotionEvent.ACTION_DOWN) {
            gestureSeq++;
            gestureDownScrollY = scrollView != null ? scrollView.getScrollY() : 0;
            gestureDownTime = ev.getDownTime();
            gestureStartedInScroll = mode == MODE_LIST && isInsideScrollView(ev.getRawX(0), ev.getRawY(0));
        } else if (masked == MotionEvent.ACTION_UP || masked == MotionEvent.ACTION_CANCEL) {
            if (gestureStartedInScroll) {
                scheduleCoastMeasurement(ev);
            }
            gestureStartedInScroll = false;
        }

        return super.dispatchTouchEvent(ev);
    }

    private boolean isInsideScrollView(float rawX, float rawY) {
        if (scrollView == null || scrollView.getVisibility() != View.VISIBLE) {
            return false;
        }
        int[] loc = new int[2];
        scrollView.getLocationOnScreen(loc);
        return rawX >= loc[0] && rawX < loc[0] + scrollView.getWidth()
                && rawY >= loc[1] && rawY < loc[1] + scrollView.getHeight();
    }

    private void scheduleCoastMeasurement(MotionEvent ev) {
        final int seq = gestureSeq;
        final int action = ev.getActionMasked();
        final long downTime = ev.getDownTime();
        final long upEventTime = ev.getEventTime();
        final long upWallMs = System.currentTimeMillis();
        final int downScrollY = gestureDownScrollY;
        final int upScrollY = scrollView != null ? scrollView.getScrollY() : 0;
        handler.postDelayed(new Runnable() {
            @Override
            public void run() {
                recordCoast(seq, action, downTime, upEventTime, upWallMs, downScrollY, upScrollY);
            }
        }, COAST_DELAY_MS);
    }

    private void recordCoast(int seq, int action, long downTime, long upEventTime, long upWallMs,
                             int downScrollY, int upScrollY) {
        int scrollNow = scrollView != null ? scrollView.getScrollY() : 0;
        long now = System.currentTimeMillis();
        int coastDelta = scrollNow - upScrollY;
        lastCoastDelta = coastDelta;

        StringBuilder sb = new StringBuilder(256);
        sb.append("{\"kind\":\"coast\",\"ts_wall_ms\":").append(now);
        sb.append(",\"gesture_id\":").append(seq);
        sb.append(",\"actionMasked\":").append(action);
        sb.append(",\"downTime\":").append(downTime);
        sb.append(",\"up_event_time\":").append(upEventTime);
        sb.append(",\"elapsed_ms\":").append(now - upWallMs);
        sb.append(",\"scroll_y_at_down\":").append(downScrollY);
        sb.append(",\"scroll_y_at_up\":").append(upScrollY);
        sb.append(",\"scroll_y_after_300ms\":").append(scrollNow);
        sb.append(",\"coast_delta_px\":").append(coastDelta);
        sb.append(",\"gesture_scroll_delta_px\":").append(upScrollY - downScrollY);
        sb.append(",\"pressure_level\":").append(pressureLevel == null ? "null" : pressureLevel);
        sb.append(",\"size_tag\":");
        appendJsonString(sb, sizeTag);
        sb.append(",\"frame_seq\":").append(frameSeq);
        sb.append('}');
        writeEvent(sb.toString());
        bumpFrame();
    }

    private String buildTouchEventJson(MotionEvent ev) {
        long ts = System.currentTimeMillis();
        int pointerCount = ev.getPointerCount();
        int historySize = ev.getHistorySize();
        StringBuilder sb = new StringBuilder(512 + pointerCount * (160 + historySize * 140));
        sb.append("{\"kind\":\"touch\",\"ts_wall_ms\":").append(ts);
        sb.append(",\"deviceId\":").append(ev.getDeviceId());
        sb.append(",\"source\":").append(ev.getSource());
        sb.append(",\"displayId\":").append(displayIdOf(ev));
        sb.append(",\"actionMasked\":").append(ev.getActionMasked());
        sb.append(",\"actionIndex\":").append(ev.getActionIndex());
        sb.append(",\"downTime\":").append(ev.getDownTime());
        sb.append(",\"eventTime\":").append(ev.getEventTime());
        sb.append(",\"pointerCount\":").append(pointerCount);
        sb.append(",\"rotation_deg\":").append(rotationDeg);
        sb.append(",\"pressure_level\":").append(pressureLevel == null ? "null" : pressureLevel.toString());
        sb.append(",\"size_tag\":");
        appendJsonString(sb, sizeTag);
        sb.append(",\"pointers\":[");
        for (int i = 0; i < pointerCount; i++) {
            if (i > 0) {
                sb.append(',');
            }
            appendPointer(sb, ev, i, false, 0);
        }
        sb.append("],\"history\":[");
        for (int h = 0; h < historySize; h++) {
            if (h > 0) {
                sb.append(',');
            }
            sb.append("{\"eventTime\":").append(ev.getHistoricalEventTime(h)).append(",\"pointers\":[");
            for (int i = 0; i < pointerCount; i++) {
                if (i > 0) {
                    sb.append(',');
                }
                appendPointer(sb, ev, i, true, h);
            }
            sb.append("]}");
        }
        sb.append("]}");
        return sb.toString();
    }

    private static void appendPointer(StringBuilder sb, MotionEvent ev, int pointerIndex,
                                      boolean historical, int pos) {
        float x;
        float y;
        float pressure;
        float touchMajor;
        float touchMinor;
        float size;
        float rawX;
        float rawY;
        if (historical) {
            x = ev.getHistoricalX(pointerIndex, pos);
            y = ev.getHistoricalY(pointerIndex, pos);
            pressure = ev.getHistoricalPressure(pointerIndex, pos);
            touchMajor = ev.getHistoricalTouchMajor(pointerIndex, pos);
            touchMinor = ev.getHistoricalTouchMinor(pointerIndex, pos);
            size = ev.getHistoricalSize(pointerIndex, pos);
            // MotionEvent exposes historical coordinates in window space only; carry the
            // current per-pointer window-to-raw offset so rawX/rawY stay in screen space.
            rawX = x + (ev.getRawX(pointerIndex) - ev.getX(pointerIndex));
            rawY = y + (ev.getRawY(pointerIndex) - ev.getY(pointerIndex));
        } else {
            x = ev.getX(pointerIndex);
            y = ev.getY(pointerIndex);
            pressure = ev.getPressure(pointerIndex);
            touchMajor = ev.getTouchMajor(pointerIndex);
            touchMinor = ev.getTouchMinor(pointerIndex);
            size = ev.getSize(pointerIndex);
            rawX = ev.getRawX(pointerIndex);
            rawY = ev.getRawY(pointerIndex);
        }
        sb.append('{');
        sb.append("\"pointerId\":").append(ev.getPointerId(pointerIndex));
        sb.append(",\"x\":").append(num(x));
        sb.append(",\"y\":").append(num(y));
        sb.append(",\"rawX\":").append(num(rawX));
        sb.append(",\"rawY\":").append(num(rawY));
        sb.append(",\"pressure\":").append(num(pressure));
        sb.append(",\"touchMajor\":").append(num(touchMajor));
        sb.append(",\"touchMinor\":").append(num(touchMinor));
        sb.append(",\"size\":").append(num(size));
        sb.append(",\"toolType\":").append(ev.getToolType(pointerIndex));
        sb.append('}');
    }

    // ---------------------------------------------------------------------------------------
    // UI
    // ---------------------------------------------------------------------------------------

    private int dp(int value) {
        return Math.round(TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, value,
                getResources().getDisplayMetrics()));
    }

    private void buildUi() {
        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setPadding(dp(3), dp(2), dp(3), dp(2));
        root.setBackgroundColor(Color.rgb(244, 246, 249));

        // Top bar: mode buttons + clear + incrementing frame sequence badge.
        LinearLayout topBar = new LinearLayout(this);
        topBar.setOrientation(LinearLayout.HORIZONTAL);
        topBar.setGravity(Gravity.CENTER_VERTICAL);
        for (int i = 0; i < 3; i++) {
            final int newMode = i;
            Button b = makeSmallButton(MODE_LABELS[i]);
            b.setOnClickListener(new View.OnClickListener() {
                @Override
                public void onClick(View v) {
                    setMode(newMode);
                }
            });
            modeButtons[i] = b;
            addWithMargin(topBar, b, dp(2), 0);
        }
        clearButton = makeSmallButton("清空");
        clearButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                clearLog();
            }
        });
        addWithMargin(topBar, clearButton, dp(2), 0);

        frameBadge = new TextView(this);
        frameBadge.setTypeface(Typeface.MONOSPACE);
        frameBadge.setTextSize(TypedValue.COMPLEX_UNIT_SP, 9);
        frameBadge.setTextColor(Color.rgb(20, 20, 20));
        frameBadge.setMaxLines(2);
        frameBadge.setPadding(dp(4), 0, 0, 0);
        LinearLayout.LayoutParams badgeLp = new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
        topBar.addView(frameBadge, badgeLp);
        root.addView(topBar, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT));

        contentContainer = new LinearLayout(this);
        contentContainer.setOrientation(LinearLayout.VERTICAL);
        LinearLayout.LayoutParams contentLp = new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f);
        contentLp.setMargins(0, dp(2), 0, 0);
        root.addView(contentContainer, contentLp);

        buildGridPage();
        buildListPage();
        buildInputPage();

        contentContainer.addView(gridPage);
        contentContainer.addView(listPage);
        contentContainer.addView(inputPage);

        setContentView(root);
    }

    private Button makeSmallButton(String text) {
        Button b = new Button(this);
        b.setText(text);
        b.setAllCaps(false);
        b.setTextSize(TypedValue.COMPLEX_UNIT_SP, 11);
        b.setMinWidth(0);
        b.setMinimumWidth(0);
        b.setMinHeight(0);
        b.setMinimumHeight(0);
        b.setPadding(dp(6), 0, dp(6), 0);
        b.setBackgroundColor(0xFFE0E0E0);
        b.setTextColor(Color.rgb(20, 20, 20));
        return b;
    }

    private void addWithMargin(LinearLayout parent, View child, int horizontalMarginPx, int heightPx) {
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, heightPx > 0 ? heightPx : dp(28));
        lp.setMargins(horizontalMarginPx, 0, horizontalMarginPx, 0);
        parent.addView(child, lp);
    }

    private void buildGridPage() {
        gridPage = new LinearLayout(this);
        gridPage.setOrientation(LinearLayout.VERTICAL);
        LinearLayout.LayoutParams pageLp = new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT);
        gridPage.setLayoutParams(pageLp);

        for (int r = 0; r < 3; r++) {
            LinearLayout row = new LinearLayout(this);
            row.setOrientation(LinearLayout.HORIZONTAL);
            LinearLayout.LayoutParams rowLp = new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f);
            for (int c = 0; c < 3; c++) {
                final int cellIndex = r * 3 + c;
                TextView cell = new TextView(this);
                cell.setGravity(Gravity.CENTER);
                cell.setTextSize(TypedValue.COMPLEX_UNIT_SP, 11);
                cell.setTextColor(Color.rgb(20, 20, 20));
                cell.setBackgroundColor(((r + c) % 2 == 0) ? 0xFFFAFAFA : 0xFFE8EEF6);
                cell.setPadding(dp(2), dp(2), dp(2), dp(2));
                cell.setText(String.format(Locale.US, "r%dc%d\nhits %d", r, c, 0));
                cell.setOnTouchListener(new View.OnTouchListener() {
                    @Override
                    public boolean onTouch(View v, MotionEvent ev) {
                        if (ev.getActionMasked() == MotionEvent.ACTION_DOWN) {
                            onGridCellDown(cellIndex, ev);
                        }
                        return true;
                    }
                });
                LinearLayout.LayoutParams cellLp = new LinearLayout.LayoutParams(0,
                        ViewGroup.LayoutParams.MATCH_PARENT, 1f);
                cellLp.setMargins(dp(2), dp(2), dp(2), dp(2));
                row.addView(cell, cellLp);
                gridCells[cellIndex] = cell;
            }
            gridPage.addView(row, rowLp);
        }
    }

    private void onGridCellDown(int cellIndex, MotionEvent ev) {
        gridHits[cellIndex]++;
        float rawX = ev.getRawX();
        float rawY = ev.getRawY();
        gridLastRawX[cellIndex] = rawX;
        gridLastRawY[cellIndex] = rawY;

        updateGridCellLabel(cellIndex);

        StringBuilder sb = new StringBuilder(256);
        sb.append("{\"kind\":\"grid_hit\",\"ts_wall_ms\":").append(System.currentTimeMillis());
        sb.append(",\"cell\":").append(cellIndex);
        sb.append(",\"hit_count\":").append(gridHits[cellIndex]);
        sb.append(",\"deviceId\":").append(ev.getDeviceId());
        sb.append(",\"source\":").append(ev.getSource());
        sb.append(",\"actionMasked\":").append(ev.getActionMasked());
        sb.append(",\"rawX\":").append(num(rawX));
        sb.append(",\"rawY\":").append(num(rawY));
        sb.append(",\"local_x\":").append(num(ev.getX()));
        sb.append(",\"local_y\":").append(num(ev.getY()));
        sb.append(",\"pressure_level\":").append(pressureLevel == null ? "null" : pressureLevel);
        sb.append(",\"size_tag\":");
        appendJsonString(sb, sizeTag);
        sb.append(",\"frame_seq\":").append(frameSeq);
        sb.append('}');
        writeEvent(sb.toString());
        bumpFrame();
    }

    private void updateGridCellLabel(int cellIndex) {
        TextView tv = gridCells[cellIndex];
        if (tv == null) {
            return;
        }
        int row = cellIndex / 3;
        int col = cellIndex % 3;
        if (gridHits[cellIndex] > 0) {
            tv.setText(String.format(Locale.US, "r%dc%d\nhits %d\n%.1f,%.1f",
                    row, col, gridHits[cellIndex], gridLastRawX[cellIndex], gridLastRawY[cellIndex]));
        } else {
            tv.setText(String.format(Locale.US, "r%dc%d\nhits %d", row, col, 0));
        }
    }

    private void buildListPage() {
        listPage = new LinearLayout(this);
        listPage.setOrientation(LinearLayout.VERTICAL);
        listPage.setLayoutParams(new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));

        LinearLayout resetBar = new LinearLayout(this);
        resetBar.setOrientation(LinearLayout.HORIZONTAL);
        resetBar.setGravity(Gravity.CENTER_VERTICAL);
        Button resetButton = makeSmallButton("复位列表至中段");
        resetButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                resetListScroll();
            }
        });
        addWithMargin(resetBar, resetButton, dp(2), dp(30));
        TextView hint = new TextView(this);
        hint.setText("  read/fling 各次测量前先点复位，再在同一段列表上做手势");
        hint.setTextSize(TypedValue.COMPLEX_UNIT_SP, 10);
        hint.setTextColor(Color.rgb(60, 60, 60));
        resetBar.addView(hint, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT));
        listPage.addView(resetBar, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT));

        scrollView = new ScrollView(this);
        scrollView.setFillViewport(false);
        LinearLayout listContent = new LinearLayout(this);
        listContent.setOrientation(LinearLayout.VERTICAL);
        for (int i = 0; i < LIST_ROW_COUNT; i++) {
            TextView row = new TextView(this);
            row.setText(String.format(Locale.US, "row %02d   scroll/fling item", i));
            row.setGravity(Gravity.CENTER_VERTICAL);
            row.setTextSize(TypedValue.COMPLEX_UNIT_SP, 14);
            row.setTextColor(Color.rgb(25, 25, 25));
            row.setPadding(dp(12), 0, dp(12), 0);
            row.setBackgroundColor((i % 2 == 0) ? 0xFFFFFFFF : 0xFFE9EEF5);
            listContent.addView(row, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(44)));
        }
        scrollView.addView(listContent);
        scrollView.setOnScrollChangeListener(new View.OnScrollChangeListener() {
            @Override
            public void onScrollChange(View v, int scrollX, int scrollY, int oldScrollX, int oldScrollY) {
                long now = System.currentTimeMillis();
                if (now - lastScrollLogMs >= 32L || Math.abs(scrollY - lastLoggedScrollY) >= 8) {
                    lastScrollLogMs = now;
                    lastLoggedScrollY = scrollY;
                    emitScrollState(scrollY, oldScrollY, now);
                    updateBadge();
                }
            }
        });
        listPage.addView(scrollView, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));
    }

    private void resetListScroll() {
        if (scrollView == null) {
            return;
        }
        final int targetY = dp(44) * LIST_RESET_ROW;
        scrollView.post(new Runnable() {
            @Override
            public void run() {
                scrollView.scrollTo(0, targetY);
            }
        });
        emitMarker("list_reset_requested");
        bumpFrame();
    }

    private void emitScrollState(int scrollY, int oldScrollY, long now) {
        StringBuilder sb = new StringBuilder(160);
        sb.append("{\"kind\":\"scroll\",\"ts_wall_ms\":").append(now);
        sb.append(",\"scroll_y\":").append(scrollY);
        sb.append(",\"delta_px\":").append(scrollY - oldScrollY);
        sb.append(",\"frame_seq\":").append(frameSeq);
        sb.append('}');
        writeEvent(sb.toString());
    }

    private void buildInputPage() {
        inputPage = new LinearLayout(this);
        inputPage.setOrientation(LinearLayout.VERTICAL);
        inputPage.setLayoutParams(new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));

        editText = new KikiEditText(this);
        editText.setSingleLine(false);
        editText.setInputType(InputType.TYPE_CLASS_TEXT
                | InputType.TYPE_TEXT_FLAG_MULTI_LINE
                | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        editText.setHorizontallyScrolling(false);
        editText.setShowSoftInputOnFocus(false);
        editText.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        editText.setTextSize(TypedValue.COMPLEX_UNIT_SP, 15);
        editText.setTextColor(Color.rgb(20, 20, 20));
        editText.setBackgroundColor(Color.WHITE);
        editText.setGravity(Gravity.TOP | Gravity.START);
        editText.setPadding(dp(8), dp(6), dp(8), dp(6));
        editText.setHint("EditText: paste / type here");
        editText.addTextChangedListener(new TextWatcher() {
            @Override
            public void beforeTextChanged(CharSequence s, int start, int count, int after) {
            }

            @Override
            public void onTextChanged(CharSequence s, int start, int before, int count) {
            }

            @Override
            public void afterTextChanged(Editable s) {
                if (!editText.handlingPaste && !editText.suppressWatcher) {
                    emitTextState("edit");
                }
            }
        });
        LinearLayout.LayoutParams editLp = new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f);
        editLp.setMargins(dp(2), dp(2), dp(2), dp(2));
        inputPage.addView(editText, editLp);

        LinearLayout actionRow = new LinearLayout(this);
        actionRow.setOrientation(LinearLayout.HORIZONTAL);
        actionRow.setGravity(Gravity.CENTER_VERTICAL);

        pressureCycleButton = makeSmallButton(pressureButtonLabel());
        pressureCycleButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                pressureIndex = (pressureIndex + 1) % PRESSURE_VALUES.length;
                pressureLevel = PRESSURE_VALUES[pressureIndex] == null
                        ? null : Integer.valueOf(PRESSURE_VALUES[pressureIndex]);
                updateTagButtons();
                emitMarker("pressure_tag_cycled");
                bumpFrame();
            }
        });
        addWithMargin(actionRow, pressureCycleButton, dp(2), dp(32));

        sizeCycleButton = makeSmallButton(sizeButtonLabel());
        sizeCycleButton.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                sizeIndex = (sizeIndex + 1) % SIZE_VALUES.length;
                sizeTag = SIZE_VALUES[sizeIndex];
                updateTagButtons();
                emitMarker("size_tag_cycled");
                bumpFrame();
            }
        });
        addWithMargin(actionRow, sizeCycleButton, dp(2), dp(32));

        Button submit = makeSmallButton("提交");
        submit.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                onSubmitClicked();
            }
        });
        addWithMargin(actionRow, submit, dp(2), dp(32));
        Button clear = makeSmallButton("清空日志");
        clear.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                clearLog();
            }
        });
        addWithMargin(actionRow, clear, dp(2), dp(32));
        inputPage.addView(actionRow, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT));
    }

    private String pressureButtonLabel() {
        String value = PRESSURE_VALUES[pressureIndex];
        return "压力:" + (value == null ? "无" : value);
    }

    private String sizeButtonLabel() {
        String value = SIZE_VALUES[sizeIndex];
        return "尺寸:" + (value == null ? "无" : value);
    }

    private void updateTagButtons() {
        if (pressureCycleButton != null) {
            pressureCycleButton.setText(pressureButtonLabel());
            styleTagButton(pressureCycleButton, pressureLevel != null);
        }
        if (sizeCycleButton != null) {
            sizeCycleButton.setText(sizeButtonLabel());
            styleTagButton(sizeCycleButton, sizeTag != null);
        }
    }

    private static void styleTagButton(Button b, boolean selected) {
        b.setBackgroundColor(selected ? 0xFF1565C0 : 0xFFE0E0E0);
        b.setTextColor(selected ? Color.WHITE : Color.rgb(20, 20, 20));
    }

    private void updateModeButtons() {
        for (int i = 0; i < 3; i++) {
            styleTagButton(modeButtons[i], i == mode);
        }
    }

    private void applyModeVisibility() {
        gridPage.setVisibility(mode == MODE_GRID ? View.VISIBLE : View.GONE);
        listPage.setVisibility(mode == MODE_LIST ? View.VISIBLE : View.GONE);
        inputPage.setVisibility(mode == MODE_INPUT ? View.VISIBLE : View.GONE);
    }

    private void setMode(int newMode) {
        if (mode == newMode) {
            emitMarker("mode_unchanged");
            return;
        }
        mode = newMode;
        applyModeVisibility();
        updateModeButtons();
        emitMarker("mode_switch");
        bumpFrame();
    }

    // ---------------------------------------------------------------------------------------
    // Text / paste / submit
    // ---------------------------------------------------------------------------------------

    private final class KikiEditText extends EditText {
        int pasteCount = 0;
        int enterCount = 0;
        boolean handlingPaste = false;
        boolean suppressWatcher = false;

        KikiEditText(Context context) {
            super(context);
        }

        @Override
        public boolean onTextContextMenuItem(int id) {
            boolean isPaste = (id == android.R.id.paste || id == android.R.id.pasteAsPlainText);
            if (isPaste) {
                pasteCount++;
            }
            boolean previous = handlingPaste;
            if (isPaste) {
                handlingPaste = true;
            }
            boolean handled = super.onTextContextMenuItem(id);
            handlingPaste = previous;
            if (isPaste) {
                emitTextState("paste");
                bumpFrame();
            }
            return handled;
        }

        @Override
        public boolean onKeyDown(int keyCode, KeyEvent event) {
            if (keyCode == KeyEvent.KEYCODE_ENTER || keyCode == KeyEvent.KEYCODE_NUMPAD_ENTER) {
                if (event.getRepeatCount() == 0) {
                    enterCount++;
                }
                suppressWatcher = true;
                boolean handled = super.onKeyDown(keyCode, event);
                suppressWatcher = false;
                emitTextState("enter_key");
                bumpFrame();
                return handled;
            }
            return super.onKeyDown(keyCode, event);
        }
    }

    private void onSubmitClicked() {
        submitCount++;
        emitTextState("submit");
        bumpFrame();
    }

    private byte[] editUtf8Bytes() {
        if (editText == null) {
            return new byte[0];
        }
        return editText.getText().toString().getBytes(StandardCharsets.UTF_8);
    }

    private void emitTextState(String reason) {
        String text = editText.getText().toString();
        byte[] utf8 = text.getBytes(StandardCharsets.UTF_8);
        StringBuilder sb = new StringBuilder(256 + text.length() * 2);
        sb.append("{\"kind\":\"text\",\"ts_wall_ms\":").append(System.currentTimeMillis());
        sb.append(",\"frame_seq\":").append(frameSeq);
        sb.append(",\"reason\":");
        appendJsonString(sb, reason);
        sb.append(",\"text\":");
        appendJsonString(sb, text);
        sb.append(",\"utf8_bytes\":").append(utf8.length);
        sb.append(",\"char_count\":").append(text.length());
        sb.append(",\"code_point_count\":").append(text.codePointCount(0, text.length()));
        sb.append(",\"paste_count\":").append(editText.pasteCount);
        sb.append(",\"enter_count\":").append(editText.enterCount);
        sb.append(",\"submit_count\":").append(submitCount);
        sb.append(",\"pressure_level\":").append(pressureLevel == null ? "null" : pressureLevel);
        sb.append(",\"size_tag\":");
        appendJsonString(sb, sizeTag);
        sb.append('}');
        writeEvent(sb.toString());
    }

    private void emitMarker(String reason) {
        StringBuilder sb = new StringBuilder(200);
        sb.append("{\"kind\":\"marker\",\"ts_wall_ms\":").append(System.currentTimeMillis());
        sb.append(",\"reason\":");
        appendJsonString(sb, reason);
        sb.append(",\"mode\":");
        appendJsonString(sb, MODE_NAMES[mode]);
        sb.append(",\"pressure_level\":").append(pressureLevel == null ? "null" : pressureLevel);
        sb.append(",\"size_tag\":");
        appendJsonString(sb, sizeTag);
        sb.append(",\"frame_seq\":").append(frameSeq);
        sb.append('}');
        writeEvent(sb.toString());
    }

    private void emitState(String reason) {
        StringBuilder sb = new StringBuilder(320);
        sb.append("{\"kind\":\"state\",\"ts_wall_ms\":").append(System.currentTimeMillis());
        sb.append(",\"reason\":");
        appendJsonString(sb, reason);
        sb.append(",\"mode\":");
        appendJsonString(sb, MODE_NAMES[mode]);
        sb.append(",\"frame_seq\":").append(frameSeq);
        sb.append(",\"rotation_deg\":").append(rotationDeg);
        sb.append(",\"real_width\":").append(realWidth);
        sb.append(",\"real_height\":").append(realHeight);
        sb.append(",\"density_dpi\":").append(densityDpi);
        sb.append(",\"grid_hits\":[");
        for (int i = 0; i < 9; i++) {
            if (i > 0) {
                sb.append(',');
            }
            sb.append(gridHits[i]);
        }
        sb.append(']');
        sb.append(",\"scroll_y\":").append(scrollView == null ? 0 : scrollView.getScrollY());
        sb.append(",\"edit_utf8_bytes\":").append(editUtf8Bytes().length);
        sb.append(",\"edit_char_count\":").append(editText == null ? 0 : editText.getText().length());
        sb.append(",\"paste_count\":").append(editText == null ? 0 : editText.pasteCount);
        sb.append(",\"enter_count\":").append(editText == null ? 0 : editText.enterCount);
        sb.append(",\"submit_count\":").append(submitCount);
        sb.append(",\"pressure_level\":").append(pressureLevel == null ? "null" : pressureLevel);
        sb.append(",\"size_tag\":");
        appendJsonString(sb, sizeTag);
        sb.append('}');
        writeEvent(sb.toString());
    }

    private void writeMeta() {
        StringBuilder sb = new StringBuilder(320);
        sb.append("{\"kind\":\"meta\",\"ts_wall_ms\":").append(System.currentTimeMillis());
        sb.append(",\"log_path\":");
        appendJsonString(sb, logPath);
        sb.append(",\"sdk_int\":").append(Build.VERSION.SDK_INT);
        sb.append(",\"model\":");
        appendJsonString(sb, Build.MODEL);
        sb.append(",\"fingerprint\":");
        appendJsonString(sb, Build.FINGERPRINT);
        sb.append(",\"rotation_deg\":").append(rotationDeg);
        sb.append(",\"real_width\":").append(realWidth);
        sb.append(",\"real_height\":").append(realHeight);
        sb.append(",\"density_dpi\":").append(densityDpi);
        sb.append(",\"pressure_level\":").append(pressureLevel == null ? "null" : pressureLevel);
        sb.append(",\"size_tag\":");
        appendJsonString(sb, sizeTag);
        sb.append('}');
        writeEvent(sb.toString());
    }

    // ---------------------------------------------------------------------------------------
    // Display info + frame badge
    // ---------------------------------------------------------------------------------------

    /**
     * MotionEvent.getDisplayId() exists at runtime on API 29+ but is not exposed in the public
     * SDK stubs, so read it reflectively; fall back to the Activity's own display id when the
     * hidden-API policy blocks the call. The Activity only receives events routed to its display.
     */
    private int displayIdOf(MotionEvent ev) {
        if (!motionEventDisplayIdChecked) {
            motionEventDisplayIdChecked = true;
            try {
                motionEventDisplayIdMethod = MotionEvent.class.getMethod("getDisplayId");
            } catch (NoSuchMethodException e) {
                motionEventDisplayIdMethod = null;
                Log.w(TAG, "MotionEvent.getDisplayId() unavailable: " + e.getMessage());
            }
        }
        if (motionEventDisplayIdMethod != null) {
            try {
                Object result = motionEventDisplayIdMethod.invoke(ev);
                if (result instanceof Integer) {
                    return (Integer) result;
                }
            } catch (Exception | LinkageError e) {
                Log.w(TAG, "MotionEvent.getDisplayId() reflection failed, using fallback: " + e.getMessage());
                motionEventDisplayIdMethod = null;
            }
        }
        return fallbackDisplayId;
    }

    @SuppressWarnings("deprecation")
    private void refreshDisplayInfo() {
        Display display = getWindowManager().getDefaultDisplay();
        fallbackDisplayId = display.getDisplayId();
        switch (display.getRotation()) {
            case Surface.ROTATION_90:
                rotationDeg = 90;
                break;
            case Surface.ROTATION_180:
                rotationDeg = 180;
                break;
            case Surface.ROTATION_270:
                rotationDeg = 270;
                break;
            case Surface.ROTATION_0:
            default:
                rotationDeg = 0;
                break;
        }
        DisplayMetrics dm = new DisplayMetrics();
        display.getRealMetrics(dm);
        realWidth = dm.widthPixels;
        realHeight = dm.heightPixels;
        densityDpi = dm.densityDpi;
    }

    private void bumpFrame() {
        frameSeq++;
        updateBadge();
    }

    private void updateBadge() {
        if (frameBadge == null) {
            return;
        }
        int sy = scrollView != null ? scrollView.getScrollY() : 0;
        String p = pressureLevel == null ? "-" : String.valueOf(pressureLevel);
        String s = sizeTag == null ? "-" : sizeTag;
        String coast = lastCoastDelta == null ? "-" : String.valueOf(lastCoastDelta);
        frameBadge.setText(String.format(Locale.US, "f%d r%d %dx%d d%d/%d sy%d c%s P:%s S:%s",
                frameSeq, rotationDeg, realWidth, realHeight, lastDeviceId, lastDisplayId, sy, coast, p, s));
    }

    // ---------------------------------------------------------------------------------------
    // Log file handling
    // ---------------------------------------------------------------------------------------

    private void openLogWriter() {
        File dir = getExternalFilesDir(null);
        if (dir == null) {
            dir = getFilesDir();
        }
        logFile = new File(dir, LOG_FILE_NAME);
        synchronized (logLock) {
            try {
                if (logWriter != null) {
                    logWriter.close();
                }
                logWriter = new OutputStreamWriter(new FileOutputStream(logFile, true), StandardCharsets.UTF_8);
                logPath = logFile.getAbsolutePath();
            } catch (IOException e) {
                Log.e(TAG, "cannot open " + logFile + ": " + e.getMessage());
                logPath = "(unavailable: " + e.getMessage() + ")";
            }
        }
    }

    private void clearLog() {
        synchronized (logLock) {
            try {
                if (logWriter != null) {
                    logWriter.close();
                }
                logWriter = new OutputStreamWriter(new FileOutputStream(logFile, false), StandardCharsets.UTF_8);
            } catch (IOException e) {
                Log.e(TAG, "clear log failed: " + e.getMessage());
            }
        }
        resetProbeCounters();
        writeMeta();
        emitState("log_cleared");
        if (editText != null) {
            emitTextState("cleared");
        }
        bumpFrame();
    }

    /**
     * "清空" starts a fresh measurement run: logs are truncated and receiver-side counters/UI
     * state are reset. Current page and pressure/size tag selections are kept.
     */
    private void resetProbeCounters() {
        for (int i = 0; i < 9; i++) {
            gridHits[i] = 0;
            gridLastRawX[i] = 0f;
            gridLastRawY[i] = 0f;
            updateGridCellLabel(i);
        }
        if (editText != null) {
            editText.suppressWatcher = true;
            editText.setText("");
            editText.pasteCount = 0;
            editText.enterCount = 0;
            editText.suppressWatcher = false;
        }
        submitCount = 0;
        lastCoastDelta = null;
        lastScrollLogMs = 0L;
        lastLoggedScrollY = scrollView != null ? scrollView.getScrollY() : 0;
    }

    private void writeEvent(String json) {
        synchronized (logLock) {
            if (logWriter != null) {
                try {
                    logWriter.write(json);
                    logWriter.write('\n');
                    logWriter.flush();
                } catch (IOException e) {
                    Log.e(TAG, "write log failed: " + e.getMessage());
                }
            }
        }
        Log.i(TAG, json);
    }

    private static String num(float value) {
        if (Float.isNaN(value) || Float.isInfinite(value)) {
            return "null";
        }
        return Float.toString(value);
    }

    private static void appendJsonString(StringBuilder sb, String value) {
        if (value == null) {
            sb.append("null");
            return;
        }
        sb.append('"');
        for (int i = 0; i < value.length(); i++) {
            char c = value.charAt(i);
            switch (c) {
                case '"':
                    sb.append("\\\"");
                    break;
                case '\\':
                    sb.append("\\\\");
                    break;
                case '\n':
                    sb.append("\\n");
                    break;
                case '\r':
                    sb.append("\\r");
                    break;
                case '\t':
                    sb.append("\\t");
                    break;
                case '\b':
                    sb.append("\\b");
                    break;
                case '\f':
                    sb.append("\\f");
                    break;
                default:
                    if (c < 0x20) {
                        sb.append(String.format(Locale.US, "\\u%04x", (int) c));
                    } else {
                        sb.append(c);
                    }
                    break;
            }
        }
        sb.append('"');
    }
}
